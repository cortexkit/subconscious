//! Resolve once for both program approval and execution. Arguments are never code inputs.

use super::{
    capture::{
        capture_known_program, capture_program, capture_program_classified,
        capture_program_for_start, capture_program_observed, ProgramReads, ProgramWitness,
    },
    settings_fingerprint::FileVersion,
    CapturedInput, GateError, InputKey, Result,
};
use crate::supervise::{ModuleSpec, SpawnProgramBinding};
use std::{
    collections::BTreeMap,
    fs::File,
    path::{Path, PathBuf},
};

/// The identity of a module's approved program files. A copy with the same
/// bytes keeps it.
pub(crate) fn approved_base(snapshot: &super::GateSnapshot, module: &str) -> subc_config::Digest {
    subc_config::raw_digest(
        &serde_json::to_vec(
            &snapshot
                .inputs
                .iter()
                .filter(|(key, _)| key.is_program() && key.module() == Some(module))
                .map(|(key, input)| (key, input.program_content()))
                .collect::<Vec<_>>(),
        )
        .expect("program inputs are serializable"),
    )
}

/// Details that a person reads in other words; see `unusable_program` in
/// `admission.rs`.
pub(crate) const NOT_SIGNED: &str = "approved executable has no validated code directory";
pub(crate) const IS_SCRIPT: &str = "script modules are refused while the config gate is on because the interpreter re-reads the script by path after the check; ship the module as a compiled program";

pub(crate) struct ProgramLaunch {
    pub(crate) spec: ModuleSpec,
    pub(crate) inputs: BTreeMap<InputKey, CapturedInput>,
    /// The hashed files, held open. The program comes first, then the covered
    /// files.
    pub(crate) files: Vec<File>,
    pub(crate) image: subc_os::RetainedFileIdentity,
    pub(crate) script: Option<crate::supervise::script::ScriptBytes>,
    bindings: Vec<(std::path::PathBuf, subc_os::RetainedFileIdentity)>,
    /// What this start and its earlier tries have read of the files.
    pub(crate) reads: ProgramReads,
    #[cfg(windows)]
    _windows_files: Vec<File>,
}

impl ProgramLaunch {
    /// The last look before the start. The bytes were read for this start in
    /// [`capture_for_start`], whatever the service remembered about them, so what
    /// counts here is whether a file changed since. On Linux the memory can tell
    /// that, and reads a file again whenever it can't.
    pub(crate) fn validate_for_spawn(&self) -> Result<()> {
        #[cfg(target_os = "linux")]
        self.check_files_again(false)?;
        #[cfg(not(target_os = "linux"))]
        self.check_files_for_start()?;
        #[cfg(target_os = "macos")]
        if self
            .executable_value()?
            .get("cdhashes")
            .and_then(|value| value.as_array())
            .is_none_or(|hashes| hashes.is_empty())
        {
            return Err(GateError::new("program_refused", NOT_SIGNED));
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
        return Err(GateError::new(
            "program_refused",
            "content binding is unsupported on this platform",
        ));
        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
        Ok(())
    }
    /// Compare the files at their paths with the captured ones, reading their
    /// bytes whatever the service remembers about them.
    pub(crate) fn check_files(&self, auxiliary_only: bool) -> Result<()> {
        self.check_files_with(auxiliary_only, capture_program_classified)
    }

    /// As [`Self::check_files`], for the start itself. A later try of a start
    /// that was put off doesn't read what an earlier one has read.
    #[cfg(not(target_os = "linux"))]
    fn check_files_for_start(&self) -> Result<()> {
        self.check_files_with(false, |path| capture_program_for_start(path, &self.reads))
    }

    /// The SHA-256 of an open file, if this start has read this version. On
    /// Linux the memory says that, also about this very try.
    // Windows starts a program without comparing its image once more.
    #[cfg_attr(windows, allow(dead_code))]
    pub(crate) fn known_sha256(&self, file: &File) -> Option<[u8; 32]> {
        if cfg!(target_os = "linux") {
            crate::program_digests::PROGRAM_DIGESTS
                .known(file)
                .map(|bytes| bytes.sha256)
        } else {
            self.reads.sha256(file)
        }
    }

    /// As [`Self::check_files`], for files whose bytes were read for this very
    /// launch or process before. One that didn't change since isn't read again.
    #[cfg(target_os = "linux")]
    pub(crate) fn check_files_again(&self, auxiliary_only: bool) -> Result<()> {
        self.check_files_with(auxiliary_only, capture_known_program)
    }

    /// As [`Self::check_files`], for a process whose program was read whole while
    /// it ran. Windows lets nobody write to the file that a process runs, so as
    /// long as the same file is there, its bytes are the same. The other files are
    /// read whole each time: another program could change one of them and put its
    /// times back.
    #[cfg(windows)]
    pub(crate) fn check_files_again(&self) -> Result<()> {
        self.check_files_with(false, |path| {
            if *path == self.spec.program {
                capture_known_program(path)
            } else {
                capture_program_classified(path)
            }
        })
    }

    fn check_files_with(
        &self,
        auxiliary_only: bool,
        capture: impl Fn(&Path) -> Result<(File, CapturedInput, bool)>,
    ) -> Result<()> {
        for (path, _) in &self.bindings {
            if auxiliary_only && *path == self.spec.program {
                continue;
            }
            let key = InputKey::Program {
                module: self.spec.module_id.clone(),
                path: path.to_string_lossy().into_owned(),
            };
            let (_, actual, _) = capture(path).map_err(|error| {
                let code = if definite_capture_error(&error) {
                    "program_refused"
                } else {
                    "config_delivery_deferred"
                };
                GateError::new(code, error.detail)
            })?;
            if self
                .inputs
                .get(&key)
                .is_none_or(|expected| expected.state != actual.state)
            {
                return Err(GateError::new(
                    "program_refused",
                    "covered file content differs from its approved witness",
                ));
            }
        }
        Ok(())
    }
    pub(crate) fn executable_value(&self) -> Result<&serde_json::Value> {
        self.inputs
            .get(&InputKey::Program {
                module: self.spec.module_id.clone(),
                path: self.spec.program.to_string_lossy().into_owned(),
            })
            .and_then(|input| match &input.value {
                subc_config::RecordedValue::Value { value } => Some(value),
                _ => None,
            })
            .ok_or_else(|| {
                GateError::new(
                    "program_refused",
                    "approved executable witness is unavailable",
                )
            })
    }
    /// Whether `image` runs the approved program: the file whose bytes were
    /// hashed for this launch and is still held open, not whatever its path
    /// names now.
    #[cfg(windows)]
    pub(crate) fn is_run_by(&self, image: &subc_os::SpawnedImage) -> std::io::Result<bool> {
        let program = self
            .files
            .first()
            .ok_or_else(|| std::io::Error::other("the approved program is not held"))?;
        image.runs_file(program)
    }
    #[cfg(windows)]
    pub(crate) fn release_hello_handles(&mut self) {
        self._windows_files.clear();
    }
}

pub(crate) fn program_files(entry: &serde_json::Value) -> Result<Vec<String>> {
    let Some(files) = entry.get("program_files") else {
        return Ok(Vec::new());
    };
    files
        .as_array()
        .ok_or_else(|| GateError::new("program_refused", "program_files must be an array"))?
        .iter()
        .map(|file| {
            let path = file
                .as_str()
                .filter(|path| Path::new(path).is_absolute())
                .ok_or_else(|| {
                    GateError::new(
                        "program_refused",
                        "program_files entries must be absolute paths",
                    )
                })?;
            Ok(path.to_owned())
        })
        .collect()
}

pub(crate) fn definite_program_change(approved: &BTreeMap<InputKey, CapturedInput>) -> bool {
    approved.iter().any(|(key, expected)| {
        let InputKey::Program { path, .. } = key else {
            return false;
        };
        if let subc_config::RecordedValue::Value { value } = &expected.value {
            if value.get("kind").and_then(|kind| kind.as_str()) == Some("script") {
                let runtime = match value.get("runtime").and_then(|runtime| runtime.as_str()) {
                    Some("bun") => crate::ScriptRuntime::Bun,
                    Some("python") => crate::ScriptRuntime::Python,
                    _ => return true,
                };
                let entry = crate::ScriptEntry::new(runtime, path.into());
                return crate::supervise::script::ScriptBytes::read(Path::new(path))
                    .map_or(true, |content| content.input(&entry) != *expected);
            }
        }
        if std::fs::metadata(path).is_ok_and(|metadata| !metadata.is_file()) {
            return true;
        }
        match capture_program(Path::new(path)) {
            Ok((_, actual)) => !actual.same_program(expected),
            Err(error) => definite_capture_error(&error),
        }
    })
}

fn definite_capture_error(error: &GateError) -> bool {
    matches!(
        error.code.as_str(),
        "program_invalid" | "input_too_large" | "path_invalid"
    )
}

fn resolve(spec: &ModuleSpec) -> Result<SpawnProgramBinding> {
    #[cfg(windows)]
    let resolved = {
        let capture = crate::supervise::windows_spawn_capture(spec)
            .map_err(|error| GateError::new("program_refused", error))?;
        let mut resolved = spec.clone();
        resolved.program = capture.path().to_path_buf();
        resolved
    };
    #[cfg(not(windows))]
    let resolved = spec.clone();
    SpawnProgramBinding::capture(&resolved)
        .map_err(|error| GateError::new("program_refused", error))
}

fn known_interpreter(path: &Path) -> bool {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    let name = name.strip_suffix(".exe").unwrap_or(name);
    matches!(name, "node" | "bun" | "deno" | "python" | "sh" | "bash")
        || name.strip_prefix("python").is_some_and(|version| {
            let mut parts = version.split('.');
            let number =
                |part: &str| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit());
            parts.next().is_some_and(number)
                && parts.next().is_none_or(number)
                && parts.next().is_none()
        })
}

#[cfg(all(test, unix))]
thread_local! {
    static BEFORE_CAPTURE: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
}

#[cfg(all(test, unix))]
pub(super) fn before_capture_for_test(hook: impl FnOnce() + 'static) {
    BEFORE_CAPTURE.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
}

#[cfg(all(test, unix))]
pub(crate) fn native_fixture_for_test() -> std::path::PathBuf {
    // Resolved from the Cargo profile directory, not from this test binary's
    // location: newer Cargo places test binaries under `build/<pkg>/<hash>/out/`,
    // away from the profile directory where `cargo build --bins` puts the fixture.
    let fixture = cortexkit_test_support::cargo_profile_bin("config-gate-fixture");
    assert!(
        fixture.is_file(),
        "config-gate-fixture not built; build subc-daemon's bins with test-support first"
    );
    fixture
}

/// The program files of `spec`, read whole whatever the service remembers about
/// them. A start is decided by this one.
pub(crate) fn capture(spec: &ModuleSpec, covered: &[String]) -> Result<ProgramLaunch> {
    capture_with(
        spec,
        covered,
        capture_program_classified,
        crate::supervise::script::ScriptBytes::read,
    )
}

/// [`capture`] for a start that may be tried again.
pub(crate) fn capture_for_start(
    spec: &ModuleSpec,
    covered: &[String],
    reads: &ProgramReads,
) -> Result<ProgramLaunch> {
    let mut launch = capture_with(
        spec,
        covered,
        |path| capture_program_for_start(path, reads),
        crate::supervise::script::ScriptBytes::read,
    )?;
    launch.reads = reads.clone();
    Ok(launch)
}

/// As [`capture`], without reading a program again that didn't change since it
/// was read last. For a plan or an approval. A start uses [`capture_for_start`].
pub(crate) fn capture_known(spec: &ModuleSpec, covered: &[String]) -> Result<ProgramLaunch> {
    capture_with(
        spec,
        covered,
        capture_known_program,
        crate::supervise::script::ScriptBytes::read,
    )
}

pub(super) struct ProgramObservation<'a> {
    check: &'a dyn Fn() -> Result<()>,
    programs: Vec<ProgramWitness>,
    scripts: Vec<(PathBuf, Option<FileVersion>)>,
}

impl<'a> ProgramObservation<'a> {
    pub(super) fn new(check: &'a dyn Fn() -> Result<()>) -> Self {
        Self {
            check,
            programs: Vec::new(),
            scripts: Vec::new(),
        }
    }

    pub(super) fn check(&self) -> Result<()> {
        (self.check)()
    }

    pub(super) fn capture(
        &mut self,
        spec: &ModuleSpec,
        covered: &[String],
    ) -> Result<ProgramLaunch> {
        self.check()?;
        let script = spec
            .script
            .as_ref()
            .map(|script| {
                let version =
                    FileVersion::at_path(&script.path).map_err(|_| GateError::capture_race())?;
                Ok::<_, GateError>((script.path.clone(), version))
            })
            .transpose()?;
        let check = self.check;
        let launch = capture_with(
            spec,
            covered,
            |path| {
                let (file, input, script, witness) = capture_program_observed(path, self.check)?;
                self.programs.push(witness);
                Ok((file, input, script))
            },
            |path| crate::supervise::script::ScriptBytes::read_for_observation(path, check),
        )
        .map_err(|error| {
            // A retained runner or covered path stopped identifying the file
            // it resolved to. Retry the observation, not an approval.
            if error.code == "plan_stale" {
                GateError::capture_race()
            } else {
                error
            }
        })?;
        if let Some((path, version)) = script {
            if !FileVersion::at_path(&path).is_ok_and(|current| current == version) {
                return Err(GateError::capture_race());
            }
            self.scripts.push((path, version));
        }
        Ok(launch)
    }

    pub(super) fn unchanged(&self) -> bool {
        self.programs.iter().all(ProgramWitness::unchanged)
            && self.scripts.iter().all(|(path, version)| {
                FileVersion::at_path(path).is_ok_and(|current| current == *version)
            })
    }
}

fn capture_with(
    spec: &ModuleSpec,
    covered: &[String],
    mut capture_file: impl FnMut(&Path) -> Result<(File, CapturedInput, bool)>,
    read_script: impl FnOnce(&Path) -> Result<crate::supervise::script::ScriptBytes>,
) -> Result<ProgramLaunch> {
    let mut command = spec.clone();
    if let Some(script) = &spec.script {
        command.program = crate::supervise::script::runner_path(script.runtime)
            .map_err(|error| GateError::new("program_refused", error))?;
    }
    let spec = &command;
    let script = spec
        .script
        .as_ref()
        .map(|entry| read_script(&entry.path))
        .transpose()?;
    let binding = resolve(spec)?;
    let mut launch = spec.clone();
    launch.program = std::path::absolute(&binding.path)
        .map_err(|error| GateError::new("program_refused", error))?;
    let mut paths = vec![launch.program.clone()];
    #[cfg(all(test, unix))]
    BEFORE_CAPTURE.with(|slot| {
        if let Some(hook) = slot.borrow_mut().take() {
            hook();
        }
    });
    let image = binding.identity;
    let launch_identity = image;
    paths.extend(covered.iter().map(Into::into));
    let mut inputs = BTreeMap::new();
    let mut files = Vec::new();
    let mut bindings = Vec::new();
    #[cfg(windows)]
    let mut windows_files = Vec::new();
    for path in paths {
        #[cfg(windows)]
        let no_delete = {
            use std::os::windows::fs::OpenOptionsExt;
            // FILE_SHARE_READ excludes both mutation and delete sharing on the
            // same file whose identity is compared with the hash descriptor.
            std::fs::OpenOptions::new()
                .read(true)
                .share_mode(1)
                .open(
                    std::fs::canonicalize(&path)
                        .map_err(|error| GateError::new("program_refused", error))?,
                )
                .map_err(|error| GateError::new("program_refused", error))?
        };
        let (file, captured, script) = capture_file(&path)?;
        if path == launch.program && (script || known_interpreter(&path)) {
            return Err(GateError::new("program_refused", IS_SCRIPT));
        }
        let retained = subc_os::retained_file_identity(&file)
            .map_err(|error| GateError::new("program_refused", error))?;
        #[cfg(windows)]
        if retained
            != subc_os::retained_file_identity(&no_delete)
                .map_err(|error| GateError::new("program_refused", error))?
        {
            return Err(GateError::stale());
        }
        if path == launch.program
            && subc_os::retained_file_identity(&file).ok() != Some(launch_identity)
        {
            return Err(GateError::stale());
        }
        inputs.insert(
            InputKey::Program {
                module: spec.module_id.clone(),
                path: path.to_string_lossy().into_owned(),
            },
            captured,
        );
        bindings.push((path, retained));
        #[cfg(windows)]
        windows_files.push(no_delete);
        files.push(file);
    }
    if let (Some(entry), Some(script)) = (&spec.script, &script) {
        inputs.insert(
            InputKey::Program {
                module: spec.module_id.clone(),
                path: entry.path.to_string_lossy().into_owned(),
            },
            script.input(entry),
        );
    }
    Ok(ProgramLaunch {
        spec: launch,
        inputs,
        reads: ProgramReads::default(),
        files,
        image,
        script,
        bindings,
        #[cfg(windows)]
        _windows_files: windows_files,
    })
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;

    #[test]
    fn config_admission_windows_retains_every_covered_file_without_delete_sharing() {
        let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/scratch")
            .join(format!("admission-windows-files-{}", std::process::id()));
        std::fs::create_dir_all(&path).unwrap();
        let covered = path.join("module.cjs");
        std::fs::write(&covered, "approved code").unwrap();
        let spec = ModuleSpec {
            script: None,
            module_id: "native-binding".into(),
            program: std::path::PathBuf::from(std::env::var_os("SystemRoot").unwrap())
                .join("System32/cmd.exe"),
            args: vec!["/C".into(), "exit 0".into()],
            env: vec![],
            reserved: false,
            reserved_prefixes: vec![],
            protocol: subc_control::ModuleProtocol::None,
            overlap: Default::default(),
            carry_containment: false,
        };
        let launch = capture(&spec, &[covered.to_string_lossy().into_owned()]).unwrap();
        assert!(launch.check_files(false).is_ok());
        assert_eq!(
            std::fs::rename(&covered, path.join("replaced.cjs"))
                .unwrap_err()
                .raw_os_error(),
            Some(32)
        );
        drop(launch);
        std::fs::rename(covered, path.join("replaced.cjs")).unwrap();
        std::fs::remove_dir_all(path).unwrap();
    }

    /// A module signs in for each of its connections. Reading a program of hundreds
    /// of megabytes each time kept a slow computer busy.
    #[test]
    fn a_running_program_is_read_once_and_its_other_files_every_time() {
        use crate::program_digests::{tests::settle, PROGRAM_DIGESTS};

        let folder = cortexkit_test_support::ScratchDir::new("running-program-read-once");
        let program = folder.join("module.exe");
        let system = std::path::PathBuf::from(std::env::var_os("SystemRoot").unwrap());
        std::fs::copy(system.join("System32/cmd.exe"), &program).unwrap();
        let covered = folder.join("module.cjs");
        std::fs::write(&covered, "approved code").unwrap();
        settle(&program);
        settle(&covered);
        let spec = ModuleSpec {
            script: None,
            module_id: "read-once".into(),
            program: program.clone(),
            args: vec![],
            env: vec![],
            reserved: false,
            reserved_prefixes: vec![],
            protocol: subc_control::ModuleProtocol::None,
            overlap: Default::default(),
            carry_containment: false,
        };
        let mut launch = capture(&spec, &[covered.to_string_lossy().into_owned()]).unwrap();
        // It waits for a command until the pipe closes.
        let mut child = std::process::Command::new(&program)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        launch.release_hello_handles();
        launch.check_files(false).unwrap();
        // What the memory relies on: nobody can write to a running program.
        assert!(std::fs::OpenOptions::new()
            .write(true)
            .open(&program)
            .is_err());

        let reads = |path: &Path| PROGRAM_DIGESTS.reads_of(path);
        let before = (reads(&program), reads(&covered));
        for _ in 0..3 {
            launch.check_files_again().unwrap();
        }
        assert_eq!((reads(&program), reads(&covered)), (before.0, before.1 + 3));

        std::fs::write(&covered, "another code!").unwrap();
        let error = launch.check_files_again().unwrap_err();
        assert_eq!(error.code, "program_refused");
        drop(child.stdin.take());
        child.wait().unwrap();
    }
}
