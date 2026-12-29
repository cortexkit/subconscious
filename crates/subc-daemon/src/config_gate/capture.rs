//! Bounded, handle-bound proposal capture. Raw bytes are ephemeral until review.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    io::{self, Read},
    path::{Path, PathBuf},
    sync::Arc,
};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use subc_config::{
    Digest, InputState, Layer, LayerValue, RecordedValue, Schema, ValidationContext,
};
use subc_control::config::{ConfigFileError, ConfigStatusFileError};
use subc_protocol::config::{
    ConfigDeclareRequest, ConfigLayer, ConfigLayerSnapshot, ConfigStatus, ConfigView,
};

use super::{
    daemon_settings, program::ProgramObservation, settings_fingerprint::FileVersion, CapturedInput,
    GateError, GateSnapshot, InputKey, Result,
};
use crate::program_digests::{ProgramBytes, ReadError, PROGRAM_DIGESTS};
use daemon_settings::DAEMON_SETTINGS_MODULE;

// A configuration document is small control-plane input, not an unbounded stream.
/// Bound untrusted JSONC reads and parsing to 1 MiB per document.
pub(super) const CONFIG_FILE_LIMIT: u64 = 1024 * 1024;
/// Bound streamed executable hashing so a proposal cannot demand an endless scan.
const PROGRAM_FILE_LIMIT: u64 = 512 * 1024 * 1024;

enum Programs<'a, 'b> {
    Skip,
    /// For a plan or an approval. Neither starts anything.
    Known,
    Observe(&'a mut ProgramObservation<'b>),
}

impl From<bool> for Programs<'_, '_> {
    fn from(programs: bool) -> Self {
        if programs {
            Self::Known
        } else {
            Self::Skip
        }
    }
}

type SettingsFileVersion = std::result::Result<Option<FileVersion>, io::ErrorKind>;

#[derive(Default)]
pub(super) struct SettingsWitness(Vec<(PathBuf, SettingsFileVersion)>);

impl SettingsWitness {
    fn version(path: &Path) -> SettingsFileVersion {
        FileVersion::at_path(path).map_err(|error| error.kind())
    }

    fn capture(&mut self, path: &Path) -> Result<CapturedFile> {
        let version = Self::version(path);
        let captured = CapturedFile::open(path);
        if version != Self::version(path) {
            return Err(GateError::capture_race());
        }
        self.0.push((path.to_owned(), version));
        captured
    }

    pub(super) fn unchanged(&self) -> bool {
        self.0
            .iter()
            .all(|(path, version)| Self::version(path) == *version)
    }
}

/// A file-object id is distinct from its bytes and from its pathname.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "platform", rename_all = "snake_case")]
pub enum FileObjectId {
    Unix {
        #[serde(with = "decimal_id")]
        device: u64,
        #[serde(with = "decimal_id")]
        inode: u64,
    },
    Windows {
        #[serde(with = "decimal_id")]
        volume_serial_number: u64,
        file_id: [u8; 16],
    },
}

pub(super) mod decimal_id {
    use serde::{Deserialize, Deserializer, Serializer};
    pub fn serialize<S: Serializer>(
        value: &u64,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        serializer.serialize_str(&value.to_string())
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<u64, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}

pub(super) fn file_object_id(file: &File) -> Result<FileObjectId> {
    let id = subc_os::retained_file_identity(file).map_err(capture_error)?;
    #[cfg(unix)]
    return Ok(FileObjectId::Unix {
        device: id.device,
        inode: id.inode,
    });
    #[cfg(windows)]
    return Ok(FileObjectId::Windows {
        volume_serial_number: id.volume_serial_number,
        file_id: id.file_id,
    });
}

/// A bounded change detector: timestamps can coalesce same-size writes, so
/// unchanged metadata must also have an equal content digest on every platform.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct UserFileMetadata {
    identity: FileObjectId,
    length: u64,
    modified: Option<std::time::SystemTime>,
    content_digest: Option<subc_config::Digest>,
}

impl UserFileMetadata {
    pub(crate) fn has_content_digest(&self) -> bool {
        self.content_digest.is_some()
    }

    pub(super) fn content_digest(&self) -> Option<&Digest> {
        self.content_digest.as_ref()
    }

    pub(crate) fn read(path: &Path) -> Result<Option<Self>> {
        let metadata = match std::fs::symlink_metadata(path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(capture_error(error)),
        };
        if !metadata.is_file() || metadata.file_type().is_symlink() {
            return Err(GateError::new(
                "path_invalid",
                "user file must be a regular file",
            ));
        }
        let file = subc_os::open_regular_nofollow(path).map_err(capture_error)?;
        let metadata = file.metadata().map_err(capture_error)?;
        let identity = file_object_id(&file)?;
        // Hash at most 1 MiB, the same bound as configuration capture. One
        // extra byte detects growth while reading. Larger or unstable files
        // have no digest and must never be classified as unchanged.
        let content_digest = if metadata.len() <= CONFIG_FILE_LIMIT {
            let mut bytes = Vec::with_capacity(metadata.len() as usize);
            (&file)
                .take(CONFIG_FILE_LIMIT + 1)
                .read_to_end(&mut bytes)
                .map_err(capture_error)?;
            let after = file.metadata().map_err(capture_error)?;
            (bytes.len() as u64 == metadata.len()
                && after.len() == metadata.len()
                && after.modified().ok() == metadata.modified().ok())
            .then(|| subc_config::raw_digest(&bytes))
        } else {
            None
        };
        Ok(Some(Self {
            identity,
            length: metadata.len(),
            modified: metadata.modified().ok(),
            content_digest,
        }))
    }
}

#[cfg(test)]
pub(crate) use super::project_registry::OfflineProjectRegistry;
pub use super::project_registry::{ProjectRegistry, RegistryRevision};

pub struct ConfigCapturer {
    /// Applying fleet values, kept in step with the store by the runtime owner.
    pub fleet: super::fleet::FleetLayers,
    pub daemon_path: PathBuf,
    pub config_home: PathBuf,
    pub projects: Arc<dyn ProjectRegistry>,
}

/// The handle remains open until capture/validation completes. It is never
/// serialized: only its file identity, byte digest and redacted values are.
pub struct CapturedFile {
    _file: Option<File>,
    pub(super) permissions: Option<std::fs::Permissions>,
    pub path: PathBuf,
    pub bytes: Option<Vec<u8>>,
    pub state: InputState,
}

fn capture_error(_: impl std::fmt::Display) -> GateError {
    // OS/parser errors can echo submitted text. Do not put it in a retained view.
    GateError::new(
        "input_unavailable",
        "configuration input could not be captured",
    )
}

pub(super) fn opened_file_state(
    file: &File,
    metadata: &std::fs::Metadata,
    bytes: &[u8],
) -> Result<InputState> {
    file_state(file_object_id(file)?, metadata, bytes)
}

fn file_state(id: FileObjectId, metadata: &std::fs::Metadata, bytes: &[u8]) -> Result<InputState> {
    let digest = subc_config::raw_digest(&serde_json::to_vec(&json!({
        "file": id, "raw": subc_config::raw_digest(bytes), "length": metadata.len(),
        "modified": metadata.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| (d.as_secs(), d.subsec_nanos())),
    })).map_err(GateError::invalid)?);
    Ok(InputState::Present { digest })
}

impl CapturedFile {
    pub fn open(path: &Path) -> Result<Self> {
        Self::open_with_read_hook(path, || {})
    }

    pub(crate) fn open_with_read_hook(path: &Path, after_read: impl FnOnce()) -> Result<Self> {
        if !path.is_absolute() {
            return Err(GateError::new(
                "path_invalid",
                "configuration input must be absolute",
            ));
        }
        let before = match std::fs::symlink_metadata(path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(Self {
                    _file: None,
                    permissions: None,
                    path: path.into(),
                    bytes: None,
                    state: InputState::Absent,
                });
            }
            Err(error) => return Err(capture_error(error)),
        };
        if !before.is_file() || before.file_type().is_symlink() {
            return Err(GateError::new(
                "path_invalid",
                "configuration input must be a regular non-symlink file",
            ));
        }
        let file = subc_os::open_regular_nofollow(path).map_err(capture_error)?;
        let metadata = file.metadata().map_err(capture_error)?;
        if !metadata.is_file() || metadata.len() > CONFIG_FILE_LIMIT {
            return Err(GateError::new(
                "input_too_large",
                "configuration document exceeds the 1 MiB JSONC limit",
            ));
        }
        let id = file_object_id(&file)?;
        let mut bytes = Vec::with_capacity(metadata.len() as usize);
        (&file)
            .take(CONFIG_FILE_LIMIT + 1)
            .read_to_end(&mut bytes)
            .map_err(capture_error)?;
        after_read();
        let after = file.metadata().map_err(capture_error)?;
        let supplied = std::fs::symlink_metadata(path).map_err(capture_error)?;
        let reopened = subc_os::open_regular_nofollow(path).map_err(capture_error)?;
        if bytes.len() as u64 > CONFIG_FILE_LIMIT {
            return Err(GateError::new(
                "input_too_large",
                "configuration document exceeds the 1 MiB JSONC limit",
            ));
        }
        if bytes.len() as u64 != metadata.len()
            || after.len() != metadata.len()
            || after.modified().ok() != metadata.modified().ok()
            || !supplied.is_file()
            || supplied.file_type().is_symlink()
            || file_object_id(&reopened)? != id
        {
            return Err(GateError::capture_race());
        }
        let state = file_state(id, &metadata, &bytes)?;
        Ok(Self {
            _file: Some(file),
            permissions: Some(metadata.permissions()),
            path: path.into(),
            bytes: Some(bytes),
            state,
        })
    }

    pub(super) fn parse(&self) -> Result<Value> {
        self.parse_with_canonical_context(|error| error)
    }

    fn parse_with_canonical_context(
        &self,
        with_context: impl FnOnce(GateError) -> GateError,
    ) -> Result<Value> {
        match &self.bytes {
            Some(bytes) => parse_layer_with_canonical_context(bytes, with_context),
            None => Ok(json!({})),
        }
    }

    pub(super) fn take_handles(&mut self) -> Vec<File> {
        self._file.take().into_iter().collect()
    }
}

pub(super) fn parse_layer(bytes: &[u8]) -> Result<Value> {
    parse_layer_with_canonical_context(bytes, |error| error)
}

fn parse_layer_with_canonical_context(
    bytes: &[u8],
    with_context: impl FnOnce(GateError) -> GateError,
) -> Result<Value> {
    subc_config::parse_layer(bytes)
        .map_err(|error| super::value_diagnostics::layer_error(error, capture_error, with_context))
}

pub struct CapturedModule {
    pub declaration: ConfigDeclareRequest,
    pub schema: Schema,
    pub view: ConfigView,
    pub file: CapturedFile,
}

pub struct CapturedConfiguration {
    pub(super) daemon_file_error: Option<GateError>,
    pub(super) stamp_skipped: Vec<subc_control::config::ConfigPlanRefusal>,
    pub diagnostic: GateSnapshot,
    pub daemon: CapturedFile,
    pub modules: BTreeMap<String, CapturedModule>,
    _program_handles: Vec<File>,
}

pub(crate) struct SettingsCapture {
    pub configuration: CapturedConfiguration,
    pub file_errors: BTreeMap<String, ConfigFileError>,
    pub(super) refused_file_digests: BTreeMap<String, Digest>,
    pub module_errors: BTreeMap<String, GateError>,
    pub(super) view_problems: BTreeMap<String, subc_protocol::config::ConfigViewProblem>,
}

impl SettingsCapture {
    pub(super) fn has_error(&self, module: &str) -> bool {
        self.module_errors.contains_key(module) || self.file_errors.contains_key(module)
    }

    pub(super) fn proposal_snapshot(&self, approved: &GateSnapshot) -> GateSnapshot {
        let mut snapshot = self.configuration.proposal_snapshot(approved);
        // A failed observation is not evidence that the approved inputs vanished.
        for (key, input) in &approved.inputs {
            if let InputKey::Declaration(module) | InputKey::Layer { module, .. } = key {
                if self.has_error(module) {
                    snapshot.inputs.insert(key.clone(), input.clone());
                }
            }
        }
        snapshot
    }

    pub(super) fn report_errors(&self, status: &mut subc_control::config::ConfigStatus) {
        status
            .ungated_modules
            .retain(|module| !self.has_error(module));
        for (module, error) in &self.module_errors {
            status.warnings.push(format!("module {module}: {error}"));
        }
        for (module, error) in &self.file_errors {
            status.warnings.push(format!(
                "module {module}: {}: {}",
                error.code, error.message
            ));
            status
                .file_errors
                .push(ConfigStatusFileError::new(module.clone(), error.clone()));
        }
    }
}

impl CapturedConfiguration {
    pub(super) fn daemon_uses_script(&self) -> bool {
        self.diagnostic.inputs.iter().any(|(key, input)| {
            matches!(key, InputKey::Entry(_))
                && matches!(&input.value, RecordedValue::Value { value } if value.get("script").is_some())
        })
    }

    /// Edit candidates bind content before the replacement file has an identity.
    /// For drift reporting, equal written bytes satisfy that approved digest;
    /// keep the original capture fingerprints for review and compare-and-swap.
    pub(crate) fn proposal_snapshot(&self, approved: &GateSnapshot) -> GateSnapshot {
        let mut snapshot = self.diagnostic.clone();
        for (key, input) in &mut snapshot.inputs {
            let InputKey::Layer { module, path } = key else {
                continue;
            };
            let Some(previous) = approved.inputs.get(key) else {
                continue;
            };
            let Some(file) = self.modules.get(module).map(|module| &module.file) else {
                continue;
            };
            if file.path.to_string_lossy() == path.as_str()
                && input.value == previous.value
                && file.bytes.as_deref().is_some_and(|bytes| {
                    previous.state
                        == InputState::Present {
                            digest: subc_config::raw_digest(bytes),
                        }
                })
            {
                input.state = previous.state.clone();
            }
        }
        snapshot
    }

    pub(crate) fn take_handles(&mut self) -> Vec<File> {
        let mut handles = std::mem::take(&mut self._program_handles);
        handles.extend(self.daemon._file.take());
        for module in self.modules.values_mut() {
            handles.extend(module.file._file.take());
        }
        handles
    }

    /// This configuration with other program files for `module`. They stay open
    /// with it.
    pub(super) fn replace_programs(&mut self, module: &str, launch: super::program::ProgramLaunch) {
        self.diagnostic = self.diagnostic.with_programs(module, &launch.inputs);
        self._program_handles.extend(launch.files);
    }

    /// A rollback may restore a path different from the current configuration's
    /// path. Bind both programs in the observed read set without restoring any
    /// historical executable bytes or trusting a historical file identity.
    pub(crate) fn capture_programs(&mut self, keys: &[InputKey]) -> Result<()> {
        for key in keys {
            if self.diagnostic.inputs.contains_key(key) {
                continue;
            }
            let InputKey::Program { path, .. } = key else {
                unreachable!()
            };
            let (file, captured, _) = capture_known_program(Path::new(path))?;
            self.diagnostic.inputs.insert(key.clone(), captured);
            self._program_handles.push(file);
        }
        Ok(())
    }
}

impl ConfigCapturer {
    pub(super) fn capture_stamp(
        &self,
        declarations: &BTreeMap<String, ConfigDeclareRequest>,
    ) -> Result<CapturedConfiguration> {
        let captured = self.capture_status(declarations)?;
        if let Some((_, error)) = captured.module_errors.into_iter().next() {
            return Err(error);
        }
        let mut configuration = captured.configuration;
        configuration.stamp_skipped = captured
            .file_errors
            .into_iter()
            .filter(|(module, _)| module != DAEMON_SETTINGS_MODULE)
            .map(
                |(module_id, error)| subc_control::config::ConfigPlanRefusal {
                    module_id,
                    path: error.pointer.unwrap_or_default(),
                    code: error.code,
                    message: error.message,
                    project_id: None,
                    workspace_id: None,
                },
            )
            .collect();
        Ok(configuration)
    }

    /// Candidate configuration only: no approved-store access, keychain work or
    /// executable capture belongs on a polled diagnostic read.
    pub(crate) fn capture_polled(
        &self,
        declarations: &BTreeMap<String, ConfigDeclareRequest>,
    ) -> Result<GateSnapshot> {
        self.capture_polled_configuration(declarations)
            .map(|captured| captured.diagnostic)
    }

    pub(crate) fn capture_polled_configuration(
        &self,
        declarations: &BTreeMap<String, ConfigDeclareRequest>,
    ) -> Result<CapturedConfiguration> {
        let daemon = CapturedFile::open(&self.daemon_path)?;
        self.capture_layers(daemon, declarations, None, false, CapturedFile::open)
    }

    /// Settings observations report invalid declarations and files per module.
    /// Planning and delivery still reject invalid inputs they select.
    pub(crate) fn capture_settings(
        &self,
        declarations: &BTreeMap<String, ConfigDeclareRequest>,
    ) -> Result<SettingsCapture> {
        self.capture_settings_with(declarations, CapturedFile::open)
    }

    pub(crate) fn capture_settings_with(
        &self,
        declarations: &BTreeMap<String, ConfigDeclareRequest>,
        layer_file: impl FnMut(&Path) -> Result<CapturedFile>,
    ) -> Result<SettingsCapture> {
        let daemon = CapturedFile::open(&self.daemon_path)?;
        self.capture_layers_observed::<true>(daemon, declarations, None, Programs::Skip, layer_file)
    }

    pub(super) fn capture_settings_files(
        &self,
        declarations: &BTreeMap<String, ConfigDeclareRequest>,
        mut layer_file: impl FnMut(&Path) -> Result<CapturedFile>,
    ) -> Result<SettingsCapture> {
        let daemon = layer_file(&self.daemon_path)?;
        self.capture_layers_observed::<true>(daemon, declarations, None, Programs::Skip, layer_file)
    }

    pub(super) fn capture_status(
        &self,
        declarations: &BTreeMap<String, ConfigDeclareRequest>,
    ) -> Result<SettingsCapture> {
        let daemon = CapturedFile::open(&self.daemon_path)?;
        self.capture_layers_observed::<true>(
            daemon,
            declarations,
            None,
            Programs::Known,
            CapturedFile::open,
        )
    }

    pub(super) fn capture_file_proposal(
        &self,
        declarations: &BTreeMap<String, ConfigDeclareRequest>,
        programs: &mut ProgramObservation<'_>,
        settings: &mut SettingsWitness,
    ) -> Result<SettingsCapture> {
        programs.check()?;
        let daemon = settings.capture(&self.daemon_path)?;
        self.capture_layers_observed::<true>(
            daemon,
            declarations,
            None,
            Programs::Observe(programs),
            |path| settings.capture(path),
        )
    }

    pub fn capture(
        &self,
        declarations: &BTreeMap<String, ConfigDeclareRequest>,
    ) -> Result<CapturedConfiguration> {
        self.capture_selected(declarations, None)
    }

    pub fn capture_modules(
        &self,
        declarations: &BTreeMap<String, ConfigDeclareRequest>,
        modules: &BTreeSet<String>,
    ) -> Result<CapturedConfiguration> {
        self.capture_selected(declarations, Some(modules))
    }

    /// Capture the selected modules' settings files without reading their
    /// programs. A settings view never uses program identity, and capturing a
    /// program hashes the whole binary. On an unstamped install (one with no
    /// approved settings store), the project poll did that for every requested
    /// project every two seconds, which kept the daemon at about two cores.
    /// Plans and approvals still use [`Self::capture_modules`].
    pub fn capture_module_settings(
        &self,
        declarations: &BTreeMap<String, ConfigDeclareRequest>,
        modules: &BTreeSet<String>,
    ) -> Result<CapturedConfiguration> {
        let daemon = CapturedFile::open(&self.daemon_path)?;
        self.capture_layers(
            daemon,
            declarations,
            Some(modules),
            false,
            CapturedFile::open,
        )
    }

    pub(super) fn project_daemon_digest(&self) -> Result<(Option<subc_config::Digest>, bool)> {
        let daemon = CapturedFile::open(&self.daemon_path)?;
        let captured =
            self.capture_layers(daemon, &BTreeMap::new(), None, false, CapturedFile::open)?;
        let digest = captured
            .daemon
            .bytes
            .as_deref()
            .map(subc_config::raw_digest);
        Ok((digest, captured.daemon_uses_script()))
    }

    pub(super) fn capture_project_user(
        &self,
        module: &str,
        declaration: &ConfigDeclareRequest,
        file: Result<CapturedFile>,
    ) -> Result<CapturedModule> {
        declaration_input(module, declaration)?;
        self.capture_module(module, declaration, |_| file)
            .map(|(module, _)| module)
    }

    fn capture_selected(
        &self,
        declarations: &BTreeMap<String, ConfigDeclareRequest>,
        selected: Option<&BTreeSet<String>>,
    ) -> Result<CapturedConfiguration> {
        let daemon = CapturedFile::open(&self.daemon_path)?;
        self.capture_layers(daemon, declarations, selected, true, CapturedFile::open)
    }

    /// The entries that `subc.jsonc` holds in this version, and the program
    /// files of `modules`.
    pub(super) fn capture_service_file(
        &self,
        file: CapturedFile,
        modules: &BTreeSet<String>,
    ) -> Result<CapturedConfiguration> {
        self.capture_layers(
            file,
            &BTreeMap::new(),
            Some(modules),
            true,
            CapturedFile::open,
        )
    }

    pub(super) fn capture_with_retained_user(
        &self,
        declarations: &BTreeMap<String, ConfigDeclareRequest>,
        selected: Option<&BTreeSet<String>>,
        mut retained: BTreeMap<PathBuf, CapturedFile>,
    ) -> Result<CapturedConfiguration> {
        let daemon = CapturedFile::open(&self.daemon_path)?;
        self.capture_layers(daemon, declarations, selected, true, |path| {
            retained
                .remove(path)
                .map_or_else(|| CapturedFile::open(path), Ok)
        })
    }

    /// Re-evaluate saved raw configuration rather than today's edited files.
    /// Program capture still opens the files at the restored configured paths.
    pub(crate) fn capture_retained(
        &self,
        target: &GateSnapshot,
        delivery: &crate::config_store::DeliverySnapshot,
    ) -> Result<CapturedConfiguration> {
        self.capture_retained_inner(target, delivery, &delivery.declarations, true, true)
    }

    pub(crate) fn capture_retained_declared(
        &self,
        target: &GateSnapshot,
        delivery: &crate::config_store::DeliverySnapshot,
        declarations: &BTreeMap<String, ConfigDeclareRequest>,
    ) -> Result<CapturedConfiguration> {
        self.capture_retained_inner(target, delivery, declarations, false, true)
    }

    pub(super) fn capture_approved_settings(
        &self,
        target: &GateSnapshot,
        delivery: &crate::config_store::DeliverySnapshot,
    ) -> Result<CapturedConfiguration> {
        let mut captured =
            self.capture_retained_inner(target, delivery, &delivery.declarations, true, false)?;
        captured.diagnostic = target.clone();
        captured.diagnostic.strip_daemon_authority();
        Ok(captured)
    }

    fn capture_retained_inner(
        &self,
        target: &GateSnapshot,
        delivery: &crate::config_store::DeliverySnapshot,
        declarations: &BTreeMap<String, ConfigDeclareRequest>,
        require_identical: bool,
        programs: bool,
    ) -> Result<CapturedConfiguration> {
        let invalid = || {
            GateError::new(
                "rollback_snapshot_unavailable",
                "retained raw configuration is absent or inconsistent",
            )
        };
        let retained_file = |layer: &ConfigLayerSnapshot, key: &InputKey| -> Result<CapturedFile> {
            let path = layer.path.as_ref().ok_or_else(invalid)?;
            let input = target.inputs.get(key).ok_or_else(invalid)?;
            if layer.bytes.as_deref().map(subc_config::raw_digest) != layer.digest {
                return Err(invalid());
            }
            Ok(CapturedFile {
                path: path.into(),
                bytes: layer.bytes.clone(),
                state: input.state.clone(),
                _file: None,
                permissions: None,
            })
        };
        let daemon = retained_file(
            delivery.daemon.as_ref().ok_or_else(invalid)?,
            &InputKey::Daemon,
        )?;
        if daemon.path != self.daemon_path || daemon.bytes.is_none() {
            return Err(invalid());
        }
        let mut files = BTreeMap::new();
        for (module, view) in &delivery.modules {
            if module == DAEMON_SETTINGS_MODULE {
                continue;
            }
            // The fleet layer is not retained input: it is merged again from
            // the held fleet rows when the user file is captured.
            let [layer] = view
                .layers
                .iter()
                .filter(|layer| layer.layer != ConfigLayer::Fleet)
                .collect::<Vec<_>>()[..]
            else {
                return Err(invalid());
            };
            if layer.layer != ConfigLayer::User
                || layer.module_id != *module
                || layer.project_id.is_some()
                || layer.workspace_id.is_some()
            {
                return Err(invalid());
            }
            let path = layer.path.as_ref().ok_or_else(invalid)?;
            let file = retained_file(
                layer,
                &InputKey::Layer {
                    module: module.clone(),
                    path: path.clone(),
                },
            )?;
            files.insert(file.path.clone(), file);
        }
        let mut declarations = declarations.clone();
        declarations.remove(DAEMON_SETTINGS_MODULE);
        let mut captured = self.capture_layers(daemon, &declarations, None, programs, |path| {
            files.remove(path).ok_or_else(invalid)
        })?;
        if !files.is_empty()
            || (require_identical
                && target
                    .inputs
                    .iter()
                    .filter(|(key, _)| {
                        !key.is_program()
                            && !key.is_project()
                            && key.module() != Some(DAEMON_SETTINGS_MODULE)
                    })
                    .ne(captured
                        .diagnostic
                        .inputs
                        .iter()
                        .filter(|(key, _)| !key.is_program())))
        {
            return Err(invalid());
        }
        let raw = daemon_settings::approved_file(self, target, delivery);
        let key = daemon_settings::user_key(self);
        let capture = daemon_settings::approved_capture(
            self,
            CapturedFile::retained(raw.path.clone(), raw.bytes.clone(), raw.state.clone()),
        );
        let module = match capture {
            Ok((module, _)) => module,
            Err(error) => {
                captured.daemon_file_error = Some(error);
                let mut view = daemon_settings::default_view();
                view.layers.push(ConfigLayerSnapshot::file(
                    DAEMON_SETTINGS_MODULE,
                    ConfigLayer::User,
                    raw.path.to_string_lossy(),
                    raw.bytes.clone(),
                ));
                CapturedModule {
                    declaration: daemon_settings::declaration(self),
                    schema: daemon_settings::schema().clone(),
                    view,
                    file: raw,
                }
            }
        };
        if let Some(input) = target.inputs.get(&key) {
            captured.diagnostic.inputs.insert(key, input.clone());
        }
        captured
            .modules
            .insert(DAEMON_SETTINGS_MODULE.into(), module);
        Ok(captured)
    }

    fn capture_layers(
        &self,
        daemon: CapturedFile,
        declarations: &BTreeMap<String, ConfigDeclareRequest>,
        selected: Option<&BTreeSet<String>>,
        programs: bool,
        layer_file: impl FnMut(&Path) -> Result<CapturedFile>,
    ) -> Result<CapturedConfiguration> {
        self.capture_layers_observed::<false>(
            daemon,
            declarations,
            selected,
            programs.into(),
            layer_file,
        )
        .map(|captured| captured.configuration)
    }

    fn capture_layers_observed<const REPORT_MODULE_ERRORS: bool>(
        &self,
        daemon: CapturedFile,
        declarations: &BTreeMap<String, ConfigDeclareRequest>,
        selected: Option<&BTreeSet<String>>,
        mut programs: Programs<'_, '_>,
        mut layer_file: impl FnMut(&Path) -> Result<CapturedFile>,
    ) -> Result<SettingsCapture> {
        let invalid_daemon =
            || GateError::new("invalid_daemon_config", "captured subc.jsonc is invalid");
        let doc = daemon.parse().map_err(|_| invalid_daemon())?;
        let mut launch_specs = BTreeMap::new();
        if let Some(bytes) = &daemon.bytes {
            let (config, _) = crate::daemon_config::parse_with_activity(
                std::str::from_utf8(bytes).map_err(|_| invalid_daemon())?,
                &self.daemon_path,
            )
            .map_err(|_| invalid_daemon())?;
            launch_specs.extend(
                config
                    .modules
                    .into_iter()
                    .map(|module| (module.module_id.clone(), module.module_spec())),
            );
            refuse_expansions(&doc, "subc", "")?;
        }
        let mut program_handles = Vec::new();
        // Launch arguments and environment participate in review verbatim;
        // credential reference objects remain redacted in diagnostic views.
        let safe_doc = redact_launch_values(&doc)?;
        let mut diagnostic = GateSnapshot::default();
        diagnostic.inputs.insert(
            InputKey::Daemon,
            CapturedInput {
                state: daemon.state.clone(),
                value: RecordedValue::new(safe_doc.clone()),
            },
        );
        if let Some(entries) = safe_doc.get("modules").and_then(Value::as_object) {
            for (module, entry) in entries {
                if module == DAEMON_SETTINGS_MODULE {
                    continue;
                }
                diagnostic.inputs.insert(
                    InputKey::Entry(module.clone()),
                    CapturedInput {
                        state: InputState::Present {
                            digest: subc_config::raw_digest(
                                &serde_json::to_vec(entry).map_err(GateError::invalid)?,
                            ),
                        },
                        value: RecordedValue::new(entry.clone()),
                    },
                );
            }
        }
        if let Some(entries) = doc
            .get("modules")
            .and_then(Value::as_object)
            .filter(|_| !matches!(programs, Programs::Skip))
        {
            for (module, entry) in entries {
                if module == DAEMON_SETTINGS_MODULE
                    || selected.is_some_and(|modules| !modules.contains(module))
                {
                    continue;
                }
                if let Some(spec) = launch_specs.get(module) {
                    let covered = super::program::program_files(entry)?;
                    let launch = match &mut programs {
                        Programs::Known => super::program::capture_known(spec, &covered),
                        Programs::Observe(observer) => observer.capture(spec, &covered),
                        Programs::Skip => unreachable!(),
                    }
                    .map_err(|mut error| {
                        error.detail = format!("{module}: {}", error.detail);
                        error
                    })?;
                    diagnostic.inputs.extend(launch.inputs);
                    program_handles.extend(launch.files);
                }
            }
        }
        let mut modules = BTreeMap::new();
        let mut file_errors = BTreeMap::new();
        let mut refused_file_digests = BTreeMap::new();
        let mut module_errors = BTreeMap::new();
        let mut view_problems = BTreeMap::new();
        let mut daemon_file_error = None;
        for (module, declaration) in declarations {
            if let Programs::Observe(observer) = &programs {
                observer.check()?;
            }
            if selected.is_some_and(|modules| !modules.contains(module)) {
                continue;
            }
            let decl_input = match declaration_input(module, declaration) {
                Ok(input) => input,
                Err(error) if REPORT_MODULE_ERRORS => {
                    module_errors.insert(module.clone(), error);
                    continue;
                }
                Err(error) => return Err(error),
            };
            let (captured, input) = match self.capture_module(module, declaration, &mut layer_file)
            {
                Ok(captured) => captured,
                Err(error)
                    if module == DAEMON_SETTINGS_MODULE
                        && !error.is_capture_race()
                        && !REPORT_MODULE_ERRORS =>
                {
                    daemon_file_error = Some(error);
                    continue;
                }
                Err(error) if REPORT_MODULE_ERRORS && !error.is_capture_race() => {
                    view_problems.insert(module.clone(), error.view_problem(None));
                    if module == DAEMON_SETTINGS_MODULE {
                        daemon_file_error = Some(error.clone());
                    }
                    if is_settings_file_error(&error) {
                        if let Some(digest) = error
                            .settings_file
                            .as_ref()
                            .and_then(|file| file.content_digest.as_ref())
                        {
                            refused_file_digests.insert(module.clone(), digest.clone());
                        }
                        file_errors.insert(module.clone(), error.into_settings_file_error());
                    } else {
                        module_errors.insert(module.clone(), error);
                    }
                    continue;
                }
                Err(error) => return Err(error),
            };
            if module != DAEMON_SETTINGS_MODULE || captured.file.bytes.is_some() {
                diagnostic.inputs.insert(
                    InputKey::Layer {
                        module: module.clone(),
                        path: captured.file.path.to_string_lossy().into_owned(),
                    },
                    input,
                );
            }
            if module != DAEMON_SETTINGS_MODULE {
                diagnostic
                    .inputs
                    .insert(InputKey::Declaration(module.clone()), decl_input);
            }
            modules.insert(module.clone(), captured);
        }
        Ok(SettingsCapture {
            configuration: CapturedConfiguration {
                daemon_file_error,
                stamp_skipped: Vec::new(),
                diagnostic,
                daemon,
                modules,
                _program_handles: program_handles,
            },
            file_errors,
            refused_file_digests,
            module_errors,
            view_problems,
        })
    }

    pub(super) fn module_settings_path(
        &self,
        module: &str,
        declaration: &ConfigDeclareRequest,
    ) -> Result<PathBuf> {
        if !declaration.project_dirs.is_empty() {
            // Workspace/project roots must come from the project registry,
            // not from directories supplied by the module.
            return Err(GateError::new(
                "config_gated",
                format!("{module}: project-tuple planning and delivery are not supported yet"),
            ));
        }
        if module.is_empty() || module.contains(['/', '\\']) || module == "." || module == ".." {
            return Err(GateError::new(
                "path_invalid",
                "module identity cannot form a layer path",
            ));
        }
        let declared = Path::new(&declaration.user_file);
        self.user_files(module)
            .into_iter()
            .find(|file| declared == file && file.is_absolute())
            .ok_or_else(|| {
                GateError::new(
                    "path_invalid",
                    format!("{module}: user layer must use its canonical config-home path"),
                )
            })
    }

    /// The two names that a module's file of the person's settings may have.
    /// The first is for a computer where a plugin of the same name, which runs
    /// without CortexKit, reads the second one in a form of its own. The module
    /// declares the first when that file exists at its start.
    fn user_files(&self, module: &str) -> [PathBuf; 2] {
        ["module.jsonc", "jsonc"].map(|ending| {
            self.config_home
                .join("cortexkit")
                .join(format!("{module}.{ending}"))
        })
    }

    /// The file that `module` will declare at its next start.
    pub(super) fn user_file_in_use(&self, module: &str) -> PathBuf {
        let [own, shared] = self.user_files(module);
        if own.symlink_metadata().is_ok() {
            own
        } else {
            shared
        }
    }

    pub(super) fn capture_module(
        &self,
        module: &str,
        declaration: &ConfigDeclareRequest,
        layer_file: impl FnOnce(&Path) -> Result<CapturedFile>,
    ) -> Result<(CapturedModule, CapturedInput)> {
        self.module_settings_path(module, declaration)?;
        let schema = declared_schema(module, declaration)?;
        let schema = self.fleet.carrying(module, declaration, schema);
        self.capture_module_with(module, declaration, schema, layer_file)
    }

    /// [`Self::capture_module`] with a schema the caller prepared from
    /// `declaration`.
    pub(super) fn capture_module_with(
        &self,
        module: &str,
        declaration: &ConfigDeclareRequest,
        schema: Schema,
        layer_file: impl FnOnce(&Path) -> Result<CapturedFile>,
    ) -> Result<(CapturedModule, CapturedInput)> {
        let expected = self.module_settings_path(module, declaration)?;
        let file_context = |mut error: GateError| {
            error.detail = format!("{module}: {}: {}", expected.display(), error.detail);
            error
        };
        let file = layer_file(&expected).map_err(|error| {
            if is_settings_file_error(&error) {
                error.at_user_file(&expected, None)
            } else {
                error
            }
        })?;
        let at_user_file = |error: GateError| error.at_user_file(&expected, file.bytes.as_deref());
        let value = file
            .parse_with_canonical_context(file_context)
            .map_err(at_user_file)?;
        let context = ValidationContext::new(module, None);
        let fleet = self.fleet.document(module, &schema);
        let mut layers: Vec<_> = super::fleet::layers::input(fleet.as_ref())
            .into_iter()
            .collect();
        let document = if module == DAEMON_SETTINGS_MODULE {
            value.clone()
        } else {
            schema
                .fit_local_file(Layer::User, Some(module), &layers, &value, &context)
                .map_err(|error| {
                    at_user_file(
                        GateError::new(
                            refusal_code(error.refusal.code),
                            format!("{module}: {}", error.refusal.path),
                        )
                        .with_settings_refusal(error.refusal),
                    )
                })?
                .document
        };
        refuse_expansions(&document, module, "").map_err(at_user_file)?;
        // Record even invalid literals through the schema projection first;
        // nothing raw is retained on the refusal path.
        let recorded = schema
            .record(&value)
            .map_err(|error| at_user_file(GateError::invalid(error)))?;
        if let Some(mut error) = super::daemon_settings::check_proxy(module, &value) {
            let place = error.settings_pointer().unwrap_or_default().to_owned();
            error.detail = format!("{module}: {place} {}", error.detail);
            return Err(at_user_file(error));
        }
        if file.bytes.is_some() {
            layers.push(LayerValue::new(Layer::User, document));
        }
        let reviewed = schema
            .review_tuple_attributed(&layers, &context)
            .map_err(|error| {
                let refusal = GateError::new(
                    refusal_code(error.refusal.code),
                    format!("{module}: {}", error.refusal.path),
                )
                .with_settings_refusal(error.refusal);
                match error.layer {
                    Some(Layer::User) => at_user_file(refusal),
                    _ => refusal,
                }
            })?;
        let layer = ConfigLayerSnapshot::file(
            module,
            ConfigLayer::User,
            expected.to_string_lossy(),
            file.bytes.clone(),
        );
        let view = ConfigView::new(
            0,
            reviewed.effective,
            reviewed.sources,
            super::fleet::layers::with_fleet(module, &[layer], fleet.as_ref(), None)?,
            ConfigStatus::Unstamped,
        );
        let input = CapturedInput {
            state: file.state.clone(),
            value: RecordedValue::new(recorded),
        };
        Ok((
            CapturedModule {
                declaration: declaration.clone(),
                schema,
                view,
                file,
            },
            input,
        ))
    }

    pub(crate) fn settings_file_error(
        &self,
        module: &str,
        declaration: &ConfigDeclareRequest,
    ) -> Result<Option<ConfigFileError>> {
        match self.capture_module(module, declaration, CapturedFile::open) {
            Ok(_) => Ok(None),
            Err(error) if is_settings_file_error(&error) => {
                Ok(Some(error.into_settings_file_error()))
            }
            Err(error) => Err(error),
        }
    }
}

impl CapturedFile {
    pub(super) fn retained(path: PathBuf, bytes: Option<Vec<u8>>, state: InputState) -> Self {
        Self {
            _file: None,
            permissions: None,
            path,
            bytes,
            state,
        }
    }
}

pub(super) fn declared_schema(module: &str, declaration: &ConfigDeclareRequest) -> Result<Schema> {
    super::settings_fingerprint::normalized_schema(&declaration.schema).map_err(|refusal| {
        GateError::invalid_declaration_schema(module, &declaration.schema, &refusal)
    })
}

pub(super) fn declaration_input(
    module: &str,
    declaration: &ConfigDeclareRequest,
) -> Result<CapturedInput> {
    let value = serde_json::to_value(declaration).map_err(GateError::invalid)?;
    let digest =
        subc_config::digest(subc_config::PURPOSE_DECLARATION, &value).map_err(|error| {
            let mut error = super::value_diagnostics::canonical_error(error, &value, "");
            error.detail = format!("{module}: {}", error.detail);
            error
        })?;
    Ok(CapturedInput {
        state: InputState::Present { digest },
        value: RecordedValue::new(redact_launch_values(&value)?),
    })
}

fn is_settings_file_error(error: &GateError) -> bool {
    error.settings_file.is_some()
        || matches!(error.code.as_str(), "value_invalid" | "input_unavailable")
}

fn redact_launch_values(value: &Value) -> Result<Value> {
    if subc_config::is_vault_reference(value) {
        return serde_json::to_value(RecordedValue::redacted(value).map_err(GateError::invalid)?)
            .map_err(GateError::invalid);
    }
    match value {
        Value::Object(object) => object
            .iter()
            .map(|(key, value)| {
                let value = redact_launch_values(value)?;
                Ok((key.clone(), value))
            })
            .collect::<Result<serde_json::Map<_, _>>>()
            .map(Value::Object),
        Value::Array(array) => array
            .iter()
            .map(redact_launch_values)
            .collect::<Result<Vec<_>>>()
            .map(Value::Array),
        value => Ok(value.clone()),
    }
}

pub(crate) fn capture_program(path: &Path) -> Result<(File, CapturedInput)> {
    let (file, input, _) = capture_program_classified(path)?;
    Ok((file, input))
}

pub(crate) fn capture_program_classified(path: &Path) -> Result<(File, CapturedInput, bool)> {
    let (file, input, script, _) = capture_program_inner(path, ProgramRead::Fresh)?;
    Ok((file, input, script))
}

/// Like [`capture_program_classified`], for a start that may be tried again.
pub(super) fn capture_program_for_start(
    path: &Path,
    reads: &ProgramReads,
) -> Result<(File, CapturedInput, bool)> {
    let (file, input, script, _) = capture_program_inner(path, ProgramRead::Start(reads))?;
    Ok((file, input, script))
}

/// Which program files the tries of one start have read whole. A start that was
/// put off doesn't read them again: a later try takes what
/// `crate::program_digests` remembers about the very version that an earlier one
/// read. Within one try every look at a file reads it, and the first try of a
/// start uses nothing from before.
#[derive(Clone, Default)]
pub(crate) struct ProgramReads(std::sync::Arc<std::sync::Mutex<KeptReads>>);

#[derive(Default)]
struct KeptReads {
    current: u64,
    /// The number of the try, and the version that it read.
    files: Vec<(u64, FileVersion)>,
    #[cfg(test)]
    fresh: usize,
}

impl ProgramReads {
    fn kept(&self) -> std::sync::MutexGuard<'_, KeptReads> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub(super) fn begin_try(&self) {
        self.kept().current += 1;
    }

    /// What an earlier try of this start read, if the file didn't change since.
    fn earlier(&self, file: &File) -> Option<ProgramBytes> {
        let version = FileVersion::from_handle(file).ok()?;
        {
            let kept = self.kept();
            kept.files
                .iter()
                .find(|(by, read)| *by < kept.current && *read == version)?;
        }
        PROGRAM_DIGESTS.known(file)
    }

    fn keep(&self, version: FileVersion) {
        let mut kept = self.kept();
        #[cfg(test)]
        {
            kept.fresh += 1;
        }
        let by = kept.current;
        // The files of earlier versions are of no use any more.
        kept.files
            .retain(|(read_by, read)| *read != version && by.saturating_sub(*read_by) <= 1);
        kept.files.push((by, version));
    }

    /// The SHA-256 of an open file, if an earlier try has read this version.
    // Windows starts a program without comparing its image once more.
    #[cfg_attr(windows, allow(dead_code))]
    pub(crate) fn sha256(&self, file: &File) -> Option<[u8; 32]> {
        self.earlier(file).map(|bytes| bytes.sha256)
    }

    // Only the Unix tests need it.
    #[cfg(test)]
    #[cfg_attr(windows, allow(dead_code))]
    pub(crate) fn fresh_reads(&self) -> usize {
        self.kept().fresh
    }
}

/// As [`capture_program_classified`], without reading a program again that
/// didn't change since it was read last. Nothing may start because of the
/// answer alone; `crate::program_digests` says what counts as unchanged.
pub(crate) fn capture_known_program(path: &Path) -> Result<(File, CapturedInput, bool)> {
    let (file, input, script, _) = capture_program_inner(path, ProgramRead::Known)?;
    Ok((file, input, script))
}

/// Which reading of a program file a caller needs.
enum ProgramRead<'a> {
    /// The bytes, whatever is remembered. For a start and for the check of a
    /// file that somebody names.
    Fresh,
    /// As `Fresh`, except for what an earlier try of the same start has read.
    Start(&'a ProgramReads),
    /// The bytes, unless this very file was read before and didn't change.
    Known,
    /// As `Known`, and `check` can end the reading. The caller gets a witness
    /// with which it can see later whether the file changed.
    Observed(&'a dyn Fn() -> Result<()>),
}

#[cfg(test)]
type ProgramReadProbe = Box<dyn FnMut(&Path)>;

#[cfg(test)]
thread_local! {
    pub(super) static PROGRAM_READ_PROBE: std::cell::RefCell<Option<ProgramReadProbe>> = const { std::cell::RefCell::new(None) };
}

pub(super) struct ProgramWitness {
    supplied: PathBuf,
    resolved: PathBuf,
    version: FileVersion,
}

impl ProgramWitness {
    pub(super) fn unchanged(&self) -> bool {
        std::fs::canonicalize(&self.supplied).is_ok_and(|current| current == self.resolved)
            && subc_os::open_regular_nofollow(&self.resolved).is_ok_and(|file| {
                FileVersion::from_handle(&file)
                    .is_ok_and(|version| version.same_bytes_as(&self.version))
            })
    }
}

pub(super) fn capture_program_observed(
    path: &Path,
    check: &dyn Fn() -> Result<()>,
) -> Result<(File, CapturedInput, bool, ProgramWitness)> {
    let (file, input, script, witness) = capture_program_inner(path, ProgramRead::Observed(check))?;
    Ok((
        file,
        input,
        script,
        witness.expect("observed capture has a witness"),
    ))
}

fn capture_program_inner(
    path: &Path,
    read: ProgramRead<'_>,
) -> Result<(File, CapturedInput, bool, Option<ProgramWitness>)> {
    let observed = matches!(read, ProgramRead::Observed(_));
    let check = || match read {
        ProgramRead::Observed(check) => check(),
        ProgramRead::Fresh | ProgramRead::Start(_) | ProgramRead::Known => Ok(()),
    };
    check()?;
    if !path.is_absolute() {
        return Err(GateError::new(
            "path_invalid",
            "covered program path must be absolute",
        ));
    }
    let resolved = std::fs::canonicalize(path).map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound {
            GateError::new("program_missing", "configured program file is absent")
        } else {
            capture_error(error)
        }
    })?;
    let file = subc_os::open_regular_nofollow(&resolved).map_err(capture_error)?;
    let before = file.metadata().map_err(capture_error)?;
    if !before.is_file() {
        return Err(GateError::new(
            "path_invalid",
            "covered program must be a regular file",
        ));
    }
    if before.len() > PROGRAM_FILE_LIMIT {
        return Err(GateError::new(
            "input_too_large",
            "covered program exceeds the 512 MiB streamed-hash limit",
        ));
    }
    let id = file_object_id(&file)?;
    let version = FileVersion::from_handle(&file).map_err(capture_error)?;
    let known = match read {
        ProgramRead::Fresh => None,
        ProgramRead::Start(reads) => reads.earlier(&file),
        ProgramRead::Known | ProgramRead::Observed(_) => PROGRAM_DIGESTS.known(&file),
    };
    let was_read = known.is_none();
    let bytes = known.map_or_else(
        || {
            #[cfg(test)]
            PROGRAM_READ_PROBE.with(|probe| {
                if let Some(probe) = probe.borrow_mut().as_mut() {
                    probe(path);
                }
            });
            read_program_bytes(&file, &check)
        },
        Ok,
    );
    check()?;
    let witness = ProgramWitness {
        supplied: path.into(),
        resolved,
        version,
    };
    let after = FileVersion::from_handle(&file).map_err(capture_error)?;
    if !after.same_bytes_as(&witness.version)
        || !witness.unchanged()
        || bytes
            .as_ref()
            .is_ok_and(|bytes| bytes.length != before.len())
    {
        return Err(if observed {
            GateError::capture_race()
        } else {
            GateError::stale()
        });
    }
    let bytes = bytes?;
    if let ProgramRead::Start(reads) = read {
        if was_read {
            reads.keep(witness.version.clone());
        }
    }
    let identity = json!({ "path": witness.resolved, "file": id, "length": bytes.length, "raw": format!("sha256:{}", bytes.hex_digest()) });
    #[cfg(target_os = "macos")]
    let identity = {
        let mut identity = identity;
        match bytes.signature {
            subc_os::code_signature::FileSignature::Signed(hashes) => {
                identity["cdhashes"] = json!(hashes
                    .into_iter()
                    .map(|hash| hash
                        .0
                        .iter()
                        .map(|byte| format!("{byte:02x}"))
                        .collect::<String>())
                    .collect::<Vec<_>>())
            }
            subc_os::code_signature::FileSignature::Unsigned => identity["cdhashes"] = json!([]),
            subc_os::code_signature::FileSignature::Invalid => {
                identity["cdhashes"] = json!([]);
                identity["signature_invalid"] = json!(true);
            }
            subc_os::code_signature::FileSignature::NotMachO => {}
        }
        identity
    };
    let state = InputState::Present {
        digest: subc_config::raw_digest(
            &serde_json::to_vec(&identity).map_err(GateError::invalid)?,
        ),
    };
    Ok((
        file,
        CapturedInput {
            state,
            value: RecordedValue::new(identity),
        },
        bytes.script,
        observed.then_some(witness),
    ))
}

fn read_program_bytes(file: &File, check: &dyn Fn() -> Result<()>) -> Result<ProgramBytes> {
    PROGRAM_DIGESTS
        .read(file, PROGRAM_FILE_LIMIT, &|| {
            check().map_err(|error| io::Error::other(error.detail))
        })
        .map_err(|error| match error {
            #[cfg(not(target_os = "macos"))]
            ReadError::TooLarge => GateError::new(
                "input_too_large",
                "covered program exceeds the 512 MiB streamed-hash limit",
            ),
            #[cfg(target_os = "macos")]
            ReadError::Invalid => GateError::new(
                "program_invalid",
                "covered program has an invalid or unsupported Mach-O structure",
            ),
            ReadError::Io(error) => capture_error(error),
        })
}

pub(super) fn refusal_code(code: subc_config::RefusalCode) -> &'static str {
    use subc_config::RefusalCode::*;
    match code {
        SchemaInvalid => "schema_invalid",
        LayerForbidden => "layer_forbidden",
        BoundViolated => "bound_violated",
        CredentialShared => "credential_shared",
        PlanStale => "plan_stale",
        _ => "value_invalid",
    }
}

pub(super) fn refuse_expansions(value: &Value, module: &str, path: &str) -> Result<()> {
    match value {
        Value::String(text) if text.contains("{env:") || text.contains("{file:") => {
            // Never the value itself: it can hold a secret beside the reference.
            let detail = format!("{module}: {path}: {}", super::file_problem::NOT_FILLED_IN);
            Err(GateError::new("value_invalid", detail).with_settings_pointer(path.to_owned()))
        }
        Value::Object(values) => {
            for (key, value) in values {
                refuse_expansions(
                    value,
                    module,
                    &format!("{path}/{}", key.replace('~', "~0").replace('/', "~1")),
                )?;
            }
            Ok(())
        }
        Value::Array(values) => {
            for (index, value) in values.iter().enumerate() {
                refuse_expansions(value, module, &format!("{path}/{index}"))?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_readers_rescan_cache_is_not_used_for_admission() {
        let rig = Rig::new();
        let program = rig.root.join("fixture-program");
        std::fs::write(&program, b"program bytes from disk").unwrap();
        let (file, approved, _, _) = capture_program_observed(&program, &|| Ok(())).unwrap();
        let mut bytes = PROGRAM_DIGESTS.read(&file, u64::MAX, &|| Ok(())).unwrap();
        bytes.sha256 = [0; 32];
        PROGRAM_DIGESTS.pretend(&program, bytes);
        let (_, diagnostic, _, _) = capture_program_observed(&program, &|| Ok(())).unwrap();
        assert_ne!(
            diagnostic, approved,
            "the observation must exercise a cache hit"
        );

        let (config, _) = crate::daemon_config::parse_with_activity(
            &json!({"version":1,"modules":{"sample":{"program":program}}}).to_string(),
            &rig.capturer.daemon_path,
        )
        .unwrap();
        let spec = config.modules[0].module_spec();
        let launch = super::super::program::capture(&spec, &[]).unwrap();
        assert_eq!(launch.inputs.values().next(), Some(&approved));
        launch.check_files(false).unwrap();
    }

    /// Toggling an attribute moves the change time alone, as Windows does by itself
    /// for a program that was just started.
    #[cfg(windows)]
    #[test]
    #[allow(clippy::permissions_set_readonly_false)] // Windows knows no other writers.
    fn a_program_counts_as_unchanged_when_only_its_change_time_moves() {
        fn version(path: &Path) -> FileVersion {
            FileVersion::from_handle(&File::open(path).unwrap()).unwrap()
        }
        let rig = Rig::new();
        let program = rig.root.join("fixture-program");
        std::fs::write(&program, b"program").unwrap();
        let capture_while = |change: fn(&Path)| {
            std::thread::sleep(std::time::Duration::from_millis(50));
            PROGRAM_READ_PROBE.with(|probe| *probe.borrow_mut() = Some(Box::new(change)));
            let captured = capture_program_classified(&program);
            PROGRAM_READ_PROBE.with(|probe| probe.borrow_mut().take());
            captured.map(drop)
        };
        capture_while(|path| {
            let before = version(path);
            for readonly in [true, false] {
                let mut permissions = std::fs::metadata(path).unwrap().permissions();
                permissions.set_readonly(readonly);
                std::fs::set_permissions(path, permissions).unwrap();
            }
            assert_ne!(version(path), before, "the change time didn't move");
        })
        .unwrap();
        let error = capture_while(|path| std::fs::write(path, b"another").unwrap()).unwrap_err();
        assert_eq!(error.code, "plan_stale");
    }

    struct Rig {
        root: PathBuf,
        _scratch: cortexkit_test_support::ScratchDir,
        capturer: ConfigCapturer,
        declarations: BTreeMap<String, ConfigDeclareRequest>,
    }
    impl Rig {
        fn new() -> Self {
            let scratch = cortexkit_test_support::ScratchDir::new("subc-gate-capture");
            std::fs::create_dir_all(scratch.join("cortexkit")).unwrap();
            let root = scratch.path().canonicalize().unwrap();
            let daemon_path = root.join("cortexkit/subc.jsonc");
            std::fs::write(&daemon_path, br#"{"version":1,"modules":{}}"#).unwrap();
            let schema = json!({
                "$schema":"https://json-schema.org/draft/2020-12/schema", "type":"object", "unevaluatedProperties":false,
                "x-ck-layers":["user"], "x-ck-apply":"live",
                "properties": {
                    "credential": {"type":"object", "description":"Vault credential", "x-ck-kind":"credential_ref", "x-ck-required":true},
                    "limit": {"type":"integer", "description":"Request limit", "default":10}
                }
            });
            let declaration = ConfigDeclareRequest::new(
                schema,
                root.join("cortexkit/a.jsonc").to_string_lossy(),
                Vec::new(),
            );
            Self {
                capturer: ConfigCapturer {
                    fleet: Default::default(),
                    daemon_path,
                    config_home: root.clone(),
                    projects: Arc::new(OfflineProjectRegistry),
                },
                declarations: BTreeMap::from([("a".into(), declaration)]),
                root,
                _scratch: scratch,
            }
        }
        fn write(&self, bytes: &[u8]) {
            std::fs::write(self.root.join("cortexkit/a.jsonc"), bytes).unwrap();
        }
    }

    #[test]
    fn config_capture_reads_the_file_that_the_module_declares_and_no_third_name() {
        let mut rig = Rig::new();
        rig.write(br#"{"credential":{"vault_ref":"shared"}, "limit":11}"#);
        let own = rig.root.join("cortexkit/a.module.jsonc");
        assert_eq!(
            rig.capturer.user_file_in_use("a"),
            rig.root.join("cortexkit/a.jsonc")
        );
        let bytes = br#"{"credential":{"vault_ref":"own"}, "limit":12}"#;
        std::fs::write(&own, bytes).unwrap();
        assert_eq!(rig.capturer.user_file_in_use("a"), own);
        for (name, accepted) in [
            ("a.module.jsonc", true),
            ("a.jsonc", true),
            ("a.other.jsonc", false),
            ("b.module.jsonc", false),
        ] {
            let path = rig.root.join("cortexkit").join(name);
            rig.declarations.get_mut("a").unwrap().user_file = path.to_string_lossy().into();
            match rig.capturer.capture(&rig.declarations) {
                Ok(captured) => {
                    assert!(accepted, "{name}");
                    let read = captured.modules["a"].view.layers[0].bytes.clone();
                    assert_eq!(read, std::fs::read(&path).ok(), "{name}");
                }
                Err(error) => assert!(
                    !accepted && error.code == "path_invalid",
                    "{name}: {error:?}"
                ),
            }
        }
    }

    #[test]
    fn config_capture_preserves_raw_reference_bytes_and_redacts_diagnostics() {
        let rig = Rig::new();
        let bytes = b"{ // reference, not its secret\n\"credential\":{\"vault_ref\":\"opaque-credential-id\"}, \"limit\":11,}\n";
        rig.write(bytes);
        let captured = rig.capturer.capture(&rig.declarations).unwrap();
        assert_eq!(
            captured.modules["a"].view.layers[0].bytes.as_deref(),
            Some(bytes.as_slice())
        );
        let diagnostic = serde_json::to_string(&captured.diagnostic.to_store().unwrap()).unwrap();
        assert!(!diagnostic.contains("opaque-credential-id"));
        assert!(diagnostic.contains("redacted"));
    }

    #[test]
    fn config_capture_refuses_literal_and_expansion_at_field_without_retaining_bytes() {
        let rig = Rig::new();
        for (value, detail) in [
            (json!("literal-password-never-retained"), "a: /credential"),
            (
                json!("{env:PRIVATE_TOKEN}"),
                "a: /credential: {env:…} and {file:…} aren't filled in",
            ),
        ] {
            rig.write(&serde_json::to_vec(&json!({"credential":value})).unwrap());
            let error = rig.capturer.capture(&rig.declarations).err().unwrap();
            assert_eq!(error.code, "value_invalid");
            assert_eq!(error.detail, detail);
            assert!(!error.to_string().contains(value.as_str().unwrap()));
        }
    }

    #[test]
    fn config_capture_replacement_with_identical_bytes_changes_read_set() {
        let rig = Rig::new();
        let bytes = br#"{"credential":{"vault_ref":"ref"}}"#;
        rig.write(bytes);
        let before = rig.capturer.capture(&rig.declarations).unwrap();
        let replacement = rig.root.join("replacement");
        std::fs::write(&replacement, bytes).unwrap();
        std::fs::remove_file(rig.root.join("cortexkit/a.jsonc")).unwrap();
        std::fs::rename(replacement, rig.root.join("cortexkit/a.jsonc")).unwrap();
        let after = rig.capturer.capture(&rig.declarations).unwrap();
        let modules = ["a".into()].into_iter().collect();
        assert_ne!(
            before.diagnostic.read_set(&modules).unwrap(),
            after.diagnostic.read_set(&modules).unwrap()
        );
    }

    #[test]
    fn config_capture_refuses_project_directories_without_opening_them() {
        let mut rig = Rig::new();
        rig.declarations.get_mut("a").unwrap().project_dirs = vec!["/not-a-registry-root".into()];
        let error = rig.capturer.capture(&rig.declarations).err().unwrap();
        assert_eq!(error.code, "config_gated");
        assert!(error.detail.contains("project-tuple planning and delivery"));
        assert!(error.detail.contains("a: project-tuple"));
    }

    #[test]
    fn config_capture_distinguishes_absent_empty_and_over_bound_files() {
        let rig = Rig::new();
        let path = rig.root.join("cortexkit/missing.jsonc");
        assert_eq!(CapturedFile::open(&path).unwrap().state, InputState::Absent);
        std::fs::write(&path, b"").unwrap();
        assert!(matches!(
            CapturedFile::open(&path).unwrap().state,
            InputState::Present { .. }
        ));
        File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_len(CONFIG_FILE_LIMIT + 1)
            .unwrap();
        assert_eq!(
            CapturedFile::open(&path).err().unwrap().code,
            "input_too_large"
        );
    }
}
