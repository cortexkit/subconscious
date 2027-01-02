//! Registry authority and retained-root captures for project settings.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
    sync::Arc,
    time::{Duration, Instant},
};

pub use super::root_io::RootIoPool;
use super::{root_io::RootIoError, GateError, Result};
use cortexkit_project_identity::{
    Approval, ApprovalState, EnumerateReply, Project, RootIdentity, RootIncarnation, RootRecord,
    Workspace,
};
use serde::{Deserialize, Serialize};
use subc_config::{Digest, Layer};

mod layers;
pub(super) mod live;
mod rpc;
mod write_back;
use layers::{open_root, OpenedRoot};
pub use layers::{LayerFile, LayerLocation};
pub use rpc::EntorhinalProjectRegistry;
pub(in crate::config_gate) use write_back::FileWritten;

pub const ENUMERATE_OP: &str = "projects.enumerate";
/// Says whether the list of [`ENUMERATE_OP`] has changed, without making it.
pub const GENERATION_OP: &str = "projects.generation";

/// How long a capture with an end of its own waits for one folder. A folder on
/// a disk that doesn't answer must not take the time of all the others.
const ONE_ROOT: Duration = Duration::from_secs(1);

fn unavailable(detail: impl std::fmt::Display) -> GateError {
    GateError::new("project_registry_unavailable", detail)
}

fn layer_unavailable(detail: impl std::fmt::Display) -> GateError {
    GateError::new("config_unavailable", detail)
}

fn changed() -> GateError {
    GateError::new(
        "config_changed_since_review",
        "CortexKit could not confirm that the settings file and its folder are still the ones you approved. Please approve the change again.",
    )
}

/// The registry publishes the legacy Windows file index, not FILE_ID_INFO's
/// 128-bit id. Keep this comparison identity separate from file capture ids.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "platform", rename_all = "snake_case")]
pub enum RegistryFileId {
    Unix {
        #[serde(with = "super::capture::decimal_id")]
        device: u64,
        #[serde(with = "super::capture::decimal_id")]
        inode: u64,
    },
    Windows {
        volume_serial: u32,
        #[serde(with = "super::capture::decimal_id")]
        file_index: u64,
    },
}

impl RegistryFileId {
    pub fn parse(text: &str) -> Result<Self> {
        let parts: Vec<_> = text.split(':').collect();
        let invalid = || unavailable("registry fileId is not a supported decimal identity");
        if parts.len() != 3
            || parts[1..]
                .iter()
                .any(|part| part.is_empty() || !part.bytes().all(|c| c.is_ascii_digit()))
        {
            return Err(invalid());
        }
        match parts[0] {
            "unix" => Ok(Self::Unix {
                device: parts[1].parse().map_err(|_| invalid())?,
                inode: parts[2].parse().map_err(|_| invalid())?,
            }),
            "windows" => Ok(Self::Windows {
                volume_serial: parts[1].parse().map_err(|_| invalid())?,
                file_index: parts[2].parse().map_err(|_| invalid())?,
            }),
            _ => Err(invalid()),
        }
    }

    fn read(file: &File) -> std::io::Result<Self> {
        #[cfg(unix)]
        {
            let id = subc_os::retained_file_identity(file)?;
            Ok(Self::Unix {
                device: id.device,
                inode: id.inode,
            })
        }
        #[cfg(windows)]
        {
            let id = subc_os::retained_file_index(file)?;
            Ok(Self::Windows {
                volume_serial: id.volume_serial,
                file_index: id.file_index,
            })
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegistryRoot {
    pub path: PathBuf,
    pub file_id: Option<RegistryFileId>,
    pub incarnation: Option<RootIncarnation>,
    pub approval: Option<Approval>,
    pub identity: Option<RootIdentity>,
}

/// What the folder of a project says about a module's settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RootSettings {
    None,
    Present,
    Unknown,
}

#[derive(Clone, Debug)]
enum RootCheckFailure {
    Pool(RootIoError),
    InvalidPath,
    OpenRefused(Arc<subc_os::OpenRegularError>),
    IdentityUnreadable(Arc<std::io::Error>),
    IdentityMismatch,
}

impl std::fmt::Display for RootCheckFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Pool(error) => std::fmt::Display::fmt(&GateError::from(*error), f),
            Self::InvalidPath => f.write_str("root must be a canonical absolute path"),
            Self::OpenRefused(error) => write!(f, "root open refused: {error}"),
            Self::IdentityUnreadable(error) => write!(f, "root identity is unreadable: {error}"),
            Self::IdentityMismatch => f.write_str("root fileId changed"),
        }
    }
}

impl RootCheckFailure {
    fn error(&self, rechecking: bool) -> GateError {
        use subc_os::OpenRegularError;
        let code = match self {
            Self::InvalidPath => "layer_root_invalid",
            Self::OpenRefused(error) => match error.as_ref() {
                OpenRegularError::Symlink => "layer_symlink",
                OpenRegularError::NotRegularFile => "layer_not_regular",
                OpenRegularError::Io(error)
                    if error.kind() == std::io::ErrorKind::NotFound && rechecking =>
                {
                    return changed()
                }
                OpenRegularError::Io(_) => "config_unavailable",
            },
            Self::IdentityMismatch if rechecking => return changed(),
            _ => "config_unavailable",
        };
        if rechecking && code.starts_with("layer_") {
            return changed();
        }
        GateError::new(code, self.to_string())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegistryProject {
    pub project_id: String,
    pub workspace_id: Option<String>,
    pub project_roots: Vec<RegistryRoot>,
    pub workspace_root: Option<RegistryRoot>,
}

impl RegistryProject {
    pub(super) fn roots(&self) -> impl Iterator<Item = &RegistryRoot> {
        self.project_roots.iter().chain(&self.workspace_root)
    }
}

/// Select explicit project IDs and every reader of the named paths or workspaces.
#[derive(Clone, Debug, Default)]
pub struct RegistryScope {
    pub projects: BTreeSet<String>,
    pub paths: BTreeSet<PathBuf>,
    pub workspaces: BTreeSet<String>,
    all_registered: bool,
    capture: CaptureLayers,
    wait_for_root: bool,
    until: Option<Instant>,
}

#[derive(Clone, Copy, Debug, Default)]
enum CaptureLayers {
    #[default]
    All,
    Targets,
}

impl RegistryScope {
    pub(super) fn targets_only(mut self) -> Self {
        self.capture = CaptureLayers::Targets;
        self
    }

    pub(super) fn waiting_for_root(mut self) -> Self {
        self.wait_for_root = true;
        self
    }

    /// Stop reading folders at `until`, and before that give each of them only a
    /// moment. A folder that doesn't answer in time counts as unreadable.
    pub(super) fn ending_at(mut self, until: Instant) -> Self {
        self.until = Some(until);
        self
    }

    pub fn new(
        projects: BTreeSet<String>,
        paths: BTreeSet<PathBuf>,
        workspaces: BTreeSet<String>,
    ) -> Self {
        Self {
            projects,
            paths,
            workspaces,
            ..Self::default()
        }
    }

    /// Scope a capture to all currently registered projects (including rootless projects).
    pub fn all() -> Self {
        Self {
            all_registered: true,
            ..Self::default()
        }
    }

    pub(super) fn include_all(&mut self) {
        self.all_registered = true;
    }

    fn includes(
        &self,
        id: &str,
        workspace: Option<&String>,
        roots: impl IntoIterator<Item = impl AsRef<Path>>,
        module: &str,
    ) -> bool {
        self.all_registered
            || self.projects.contains(id)
            || workspace.is_some_and(|id| self.workspaces.contains(id))
            || roots
                .into_iter()
                .any(|root| self.paths.contains(&layer_path(root.as_ref(), module)))
    }
}

/// Inputs of one tuple, after assigning a same-root layer to the project only.
pub struct ProjectLayers<'a> {
    pub workspace: Option<(&'a Path, &'a LayerFile)>,
    pub project: Option<(&'a Path, &'a LayerFile)>,
}

/// Only the affected entries participate in the digest; a global enumeration
/// generation would invalidate reviews after unrelated registry edits.
#[derive(Clone, Serialize, Deserialize)]
pub struct RegistryRevision {
    pub module: String,
    pub projects: Vec<RegistryProject>,
    #[serde(skip)]
    opened: Arc<BTreeMap<PathBuf, Arc<RootProbe>>>,
    #[serde(skip)]
    metadata_errors: BTreeMap<String, GateError>,
}

type RootProbe = std::result::Result<OpenedRoot, RootCheckFailure>;

impl std::fmt::Debug for RegistryRevision {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RegistryRevision")
            .field("module", &self.module)
            .field("projects", &self.projects)
            .finish_non_exhaustive()
    }
}

impl PartialEq for RegistryRevision {
    fn eq(&self, other: &Self) -> bool {
        self.module == other.module && self.projects == other.projects
    }
}
impl Eq for RegistryRevision {}

impl RegistryRevision {
    pub async fn from_enumerate(
        pool: &RootIoPool,
        reply: &EnumerateReply,
        module: &str,
        affected: &BTreeSet<String>,
    ) -> Result<Self> {
        let mut revision = Self::parse_enumeration(reply, module, affected)?;
        revision
            .capture_roots(pool, &RegistryScope::default())
            .await;
        Ok(revision)
    }

    pub async fn from_scope(
        pool: &RootIoPool,
        reply: &EnumerateReply,
        module: &str,
        scope: &RegistryScope,
    ) -> Result<Self> {
        let affected = reply
            .projects
            .iter()
            .filter_map(|project| {
                let roots = project
                    .root_records
                    .iter()
                    .flatten()
                    .filter(|root| eligible(root))
                    .map(|root| root.root.as_str());
                let workspace = reply
                    .workspaces
                    .iter()
                    .filter(|workspace| {
                        project.workspace_id.as_ref() == Some(&workspace.workspace_id)
                    })
                    .filter_map(approved_workspace_root);
                scope
                    .includes(
                        &project.project_id,
                        project.workspace_id.as_ref(),
                        roots.chain(workspace),
                        module,
                    )
                    .then(|| project.project_id.clone())
            })
            .collect();
        let mut revision = Self::parse_enumeration(reply, module, &affected)?;
        revision.capture_roots(pool, scope).await;
        Ok(revision)
    }

    fn parse_enumeration(
        reply: &EnumerateReply,
        module: &str,
        affected: &BTreeSet<String>,
    ) -> Result<Self> {
        validate_module(module)?;
        let mut projects = Vec::new();
        let mut metadata_errors = BTreeMap::new();
        for id in affected {
            let mut matches = reply
                .projects
                .iter()
                .filter(|project| project.project_id == *id);
            let project = matches
                .next()
                .ok_or_else(|| unavailable(format!("{id}: project is not registered")))?;
            if matches.next().is_some() {
                return Err(unavailable(format!("{id}: duplicate project identity")));
            }
            let read_id =
                |text, path, errors: &mut BTreeMap<String, GateError>| match parse_id(text) {
                    Ok(file_id) => file_id,
                    Err(_) => {
                        errors.entry(id.clone()).or_insert_with(|| {
                            layer_unavailable(format!("{id}: root {path}: invalid registry fileId"))
                        });
                        None
                    }
                };
            let mut project_roots = project
                .root_records
                .iter()
                .flatten()
                .filter(|root| eligible(root))
                .map(|root| RegistryRoot {
                    path: root.root.clone().into(),
                    file_id: read_id(
                        root.file_id.as_deref(),
                        root.root.as_str(),
                        &mut metadata_errors,
                    ),
                    incarnation: root.incarnation.clone(),
                    approval: Some(root.approval.clone()),
                    identity: Some(root.identity.clone()),
                })
                .collect::<Vec<_>>();
            project_roots.sort_by(|a, b| a.path.cmp(&b.path));
            if project_roots
                .windows(2)
                .any(|pair| pair[0].path == pair[1].path)
            {
                return Err(unavailable(format!("{id}: duplicate root path")));
            }
            let workspace_root = if let Some(workspace_id) = &project.workspace_id {
                let mut matches = reply
                    .workspaces
                    .iter()
                    .filter(|workspace| workspace.workspace_id == *workspace_id);
                let workspace = matches.next().ok_or_else(|| {
                    unavailable(format!("{id}: workspace {workspace_id} is not registered"))
                })?;
                if matches.next().is_some() {
                    return Err(unavailable(format!("{id}: duplicate workspace identity")));
                }
                approved_workspace_root(workspace).map(|path| {
                    let file_id = read_id(workspace.file_id.as_deref(), path, &mut metadata_errors);
                    if workspace.file_id.is_none() {
                        metadata_errors.entry(id.clone()).or_insert_with(|| {
                            layer_unavailable(format!("{id}: workspace root {path} has no fileId"))
                        });
                    }
                    RegistryRoot {
                        path: path.into(),
                        file_id,
                        incarnation: None,
                        approval: workspace.approval.clone(),
                        identity: None,
                    }
                })
            } else {
                None
            };
            projects.push(RegistryProject {
                project_id: id.clone(),
                workspace_id: project.workspace_id.clone(),
                project_roots,
                workspace_root,
            });
        }
        Ok(Self {
            module: module.into(),
            projects,
            opened: Arc::default(),
            metadata_errors,
        })
    }

    async fn capture_roots(&mut self, pool: &RootIoPool, scope: &RegistryScope) {
        // Open and read once per physical path, regardless of the layer role.
        let mut paths = BTreeMap::<_, Vec<_>>::new();
        for project in &self.projects {
            for root in project.roots() {
                let allowed = paths.entry(root.path.clone()).or_default();
                if !self.metadata_errors.contains_key(&project.project_id) {
                    allowed.push(root.file_id.clone());
                }
            }
        }
        let mut probes = paths.into_iter();
        let leaf = std::ffi::OsString::from(format!("{}.jsonc", self.module));
        let mut observed = BTreeMap::new();
        let deadline = scope.wait_for_root.then(|| pool.deadline());
        loop {
            let jobs: Vec<_> = probes
                .by_ref()
                .take(pool.batch_slots())
                .map(|(root, allowed)| {
                    let path = root.clone();
                    let leaf = (matches!(scope.capture, CaptureLayers::All)
                        || scope.paths.contains(&layer_path(&path, &self.module)))
                    .then(|| leaf.clone());
                    let deadline = match scope.until {
                        Some(until) => until.min(Instant::now() + ONE_ROOT),
                        None => deadline.unwrap_or_else(|| pool.deadline()),
                    };
                    (
                        root,
                        pool.start_read(path.clone(), deadline, scope.wait_for_root, move || {
                            open_root(&path, leaf.as_deref(), &allowed)
                        }),
                    )
                })
                .collect();
            if jobs.is_empty() {
                break;
            }
            for (root, job) in jobs {
                let result = job.await;
                observed.insert(
                    root,
                    Arc::new(
                        result
                            .map_err(RootCheckFailure::Pool)
                            .and_then(|probe| probe),
                    ),
                );
            }
        }
        // A registry record may name a root without its file id. Fill that gap
        // from the identity of the root handle we actually opened, so a later
        // recheck can tell when the folder at that path was swapped, even when
        // the registry's own token is unchanged.
        self.set_opened(observed);
    }

    fn set_opened(&mut self, observed: BTreeMap<PathBuf, Arc<RootProbe>>) {
        for project in &mut self.projects {
            for root in project
                .project_roots
                .iter_mut()
                .chain(&mut project.workspace_root)
            {
                if let (None, Some(Ok(opened))) =
                    (&root.file_id, observed.get(&root.path).map(AsRef::as_ref))
                {
                    root.file_id = Some(opened.id.clone());
                }
            }
        }
        self.opened = Arc::new(observed);
    }

    fn opened_root(&self, root: &RegistryRoot, rechecking: bool) -> Result<&OpenedRoot> {
        let opened = self
            .opened
            .get(&root.path)
            .ok_or_else(|| layer_unavailable("registry root was not captured"))?
            .as_ref()
            .as_ref()
            .map_err(|error| error.error(rechecking))?;
        if root.file_id.as_ref() != Some(&opened.id) {
            return Err(RootCheckFailure::IdentityMismatch.error(rechecking));
        }
        Ok(opened)
    }

    /// For the folder of every project and workspace: whether it holds settings
    /// for this module. A folder that no longer exists holds none.
    pub(super) fn root_settings(&self) -> Vec<(PathBuf, RootSettings)> {
        let mut found = Vec::new();
        for project in &self.projects {
            for root in project.roots() {
                let settings = if self.metadata_errors.contains_key(&project.project_id) {
                    RootSettings::Unknown
                } else {
                    self.settings_in(root)
                };
                found.push((layer_path(&root.path, &self.module), settings));
            }
        }
        found
    }

    /// By settings file of a project or workspace: what it holds, `None` for a
    /// file that isn't there. A file that couldn't be read is missing here.
    pub(super) fn layer_digests(&self) -> BTreeMap<PathBuf, Option<Digest>> {
        let mut digests = BTreeMap::new();
        for project in &self.projects {
            for root in project.roots() {
                if let Ok((_, location)) = self.layer_location(&project.project_id, &root.path) {
                    digests.insert(
                        layer_path(&root.path, &self.module),
                        location.file.as_ref().map(|file| file.digest.clone()),
                    );
                }
            }
        }
        digests
    }

    fn settings_in(&self, root: &RegistryRoot) -> RootSettings {
        let Some(opened) = self.opened.get(&root.path) else {
            return RootSettings::Unknown;
        };
        match opened.as_ref() {
            Err(RootCheckFailure::OpenRefused(error))
                if matches!(error.as_ref(), subc_os::OpenRegularError::Io(error)
                    if error.kind() == std::io::ErrorKind::NotFound) =>
            {
                RootSettings::None
            }
            Err(_) => RootSettings::Unknown,
            Ok(opened) => match location(opened) {
                Err(_) => RootSettings::Unknown,
                Ok(location) => match &location.file {
                    None => RootSettings::None,
                    Some(file) => match super::capture::parse_layer(&file.bytes) {
                        Ok(serde_json::Value::Object(settings)) if settings.is_empty() => {
                            RootSettings::None
                        }
                        _ => RootSettings::Present,
                    },
                },
            },
        }
    }

    pub(super) fn project(&self, id: &str) -> Result<&RegistryProject> {
        self.projects
            .iter()
            .find(|project| project.project_id == id)
            .ok_or_else(|| {
                GateError::new(
                    "unknown_project",
                    format!("{id}: project is not registered"),
                )
            })
    }

    /// Borrow a retained root and its layer observation for a registered project.
    pub fn layer_location(&self, id: &str, root: &Path) -> Result<(&File, &LayerLocation)> {
        let opened = self.layer_root(id, root)?;
        Ok((&opened.handle, location(opened)?))
    }

    pub(super) fn observed_layer_file(
        &self,
        id: &str,
        root: &Path,
        path: &Path,
        layer: &subc_protocol::config::ConfigLayer,
    ) -> Result<Option<Vec<u8>>> {
        use subc_protocol::config::ConfigLayer;
        let opened = self.layer_root(id, root)?;
        let attribute = |error: GateError| {
            // Root and registry failures have no resolved file. Attribute only
            // an error from reading the settings location in the retained root.
            if opened.layer.as_ref().is_some_and(|layer| layer.is_err())
                || opened.live_layer.is_some()
            {
                let layer = if *layer == ConfigLayer::Workspace {
                    Layer::Workspace
                } else {
                    Layer::Project
                };
                error
                    .at_settings_layer(layer)
                    .with_settings_path(|_| path.to_str().map(str::to_owned))
            } else {
                error
            }
        };
        if let Some(live) = &opened.live_layer {
            return live
                .as_ref()
                .map(|layer| layer.bytes.clone())
                .map_err(|error| attribute(error.clone()));
        }
        let location = location(opened).map_err(attribute)?;
        Ok(location.file.as_ref().map(|file| file.bytes.clone()))
    }

    fn layer_root(&self, id: &str, root: &Path) -> Result<&OpenedRoot> {
        let project = self.project(id)?;
        if let Some(error) = self.metadata_errors.get(id) {
            return Err(error.clone());
        }
        let mut opened = None;
        for record in project.roots().filter(|record| record.path == root) {
            opened = Some(self.opened_root(record, false)?);
        }
        opened.ok_or_else(|| {
            GateError::new(
                "layer_root_invalid",
                "project does not authorize this layer root",
            )
        })
    }

    /// Resolve present tuple inputs or return this project's refusal alone.
    pub fn project_layers(&self, id: &str) -> Result<ProjectLayers<'_>> {
        let project = self.project(id)?;
        if let Some(error) = self.metadata_errors.get(id) {
            return Err(error.clone());
        }
        let input = |root: &RegistryRoot| -> Result<_> {
            let opened = self.opened_root(root, false)?;
            Ok(location(opened)?.file.as_ref())
        };
        let mut project_layer = None;
        for root in &project.project_roots {
            if let Some(file) = input(root)? {
                if project_layer.is_some() {
                    return Err(ambiguous(id));
                }
                project_layer = Some((root.path.as_path(), file));
            }
        }
        let workspace = if let Some(root) = &project.workspace_root {
            let file = input(root)?;
            file.filter(|_| !project_layer.is_some_and(|(path, _)| path == root.path))
                .map(|file| (root.path.as_path(), file))
        } else {
            None
        };
        Ok(ProjectLayers {
            workspace,
            project: project_layer,
        })
    }

    /// Include authorized locations even if the file is absent, unreadable,
    /// deleted or not selected as the tuple's current project layer.
    pub fn readers(&self, path: &Path) -> BTreeSet<String> {
        self.projects
            .iter()
            .filter(|project| {
                project
                    .roots()
                    .any(|root| layer_path(&root.path, &self.module) == path)
            })
            .map(|project| project.project_id.clone())
            .collect()
    }

    pub fn readers_before_or_proposed(&self, proposed: &Self, path: &Path) -> BTreeSet<String> {
        self.readers(path)
            .into_iter()
            .chain(proposed.readers(path))
            .collect()
    }

    pub fn digest(&self) -> Result<Digest> {
        subc_config::digest(
            subc_config::PURPOSE_SNAPSHOT,
            &serde_json::json!({"kind":"project-registry-v1","registry":self}),
        )
        .map_err(GateError::invalid)
    }

    pub(super) fn digest_for_project(&self, id: &str) -> Result<Digest> {
        subc_config::digest(
            subc_config::PURPOSE_SNAPSHOT,
            &serde_json::json!(["project-registry-entry-v1", self.module, self.project(id)?]),
        )
        .map_err(GateError::invalid)
    }

    /// Compare freshly derived affected entries and touched layer identities,
    /// not the enumeration generation or bytes of other layer files.
    pub fn recheck(&self, current: &Self, scope: &RegistryScope) -> Result<()> {
        fn affected<'a>(
            revision: &'a RegistryRevision,
            scope: &RegistryScope,
        ) -> BTreeMap<&'a str, &'a RegistryProject> {
            revision
                .projects
                .iter()
                .filter(|project| {
                    scope.includes(
                        &project.project_id,
                        project.workspace_id.as_ref(),
                        project.roots().map(|root| &root.path),
                        &revision.module,
                    )
                })
                .map(|project| (project.project_id.as_str(), project))
                .collect()
        }
        let before = affected(self, scope);
        let after = affected(current, scope);
        if self.module != current.module || before != after {
            return Err(changed());
        }
        for (id, project) in after {
            if let Some(error) = current.metadata_errors.get(id) {
                return Err(error.clone());
            }
            for root in project.roots() {
                let opened = current.opened_root(root, true)?;
                if !scope.paths.contains(&layer_path(&root.path, &self.module)) {
                    continue;
                }
                let previous = self.opened_root(root, true)?;
                let now = location(opened).map_err(|error| {
                    if error.code.starts_with("layer_") {
                        changed()
                    } else {
                        error
                    }
                })?;
                if !location(previous)?.same_identity(now) {
                    return Err(changed());
                }
            }
        }
        Ok(())
    }
}

fn location(opened: &OpenedRoot) -> Result<&LayerLocation> {
    opened
        .layer
        .as_ref()
        .ok_or_else(|| layer_unavailable("registry layer was not captured"))?
        .as_ref()
        .map_err(|error| GateError::new(&error.code, &error.detail))
}

fn parse_id(text: Option<&str>) -> Result<Option<RegistryFileId>> {
    text.map(RegistryFileId::parse).transpose()
}

fn validate_module(module: &str) -> Result<()> {
    if module.is_empty()
        || module.contains(['/', '\\', ':', '\0'])
        || module == "."
        || module == ".."
    {
        return Err(unavailable("module identity cannot form a layer path"));
    }
    Ok(())
}

pub(super) fn layer_path(root: &Path, module: &str) -> PathBuf {
    root.join(".cortexkit").join(format!("{module}.jsonc"))
}

/// Entorhinal's enumerate contract makes every listed root canonical; only one
/// eligible root may contain a given module's project layer.
/// Presence must come from opens beneath retained root handles, never from a
/// caller-proposed root or an unanchored pathname probe.
pub fn project_layer_root<'a>(
    project: &'a Project,
    module: &str,
    present: &BTreeSet<PathBuf>,
) -> Result<Option<&'a RootRecord>> {
    validate_module(module)?;
    let candidates: Vec<_> = project
        .root_records
        .iter()
        .flatten()
        .filter(|root| {
            eligible(root) && present.contains(&layer_path(Path::new(&root.root), module))
        })
        .collect();
    if candidates.len() > 1 {
        return Err(GateError::new(
            "layer_root_ambiguous",
            format!(
                "{}: multiple project layer roots: {}",
                project.project_id,
                candidates
                    .iter()
                    .map(|root| root.root.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        ));
    }
    Ok(candidates.into_iter().next())
}

fn ambiguous(project: &str) -> GateError {
    GateError::new(
        "layer_root_ambiguous",
        format!("{project}: more than one project root contains the layer"),
    )
}

fn eligible(root: &RootRecord) -> bool {
    root.approval.state == ApprovalState::Approved
        && matches!(
            root.identity,
            RootIdentity::Bound | RootIdentity::Unverifiable
        )
        && (root.identity == RootIdentity::Bound && root.incarnation.is_some()
            || root.file_id.is_some())
}

/// The folder of each accepted project, with its id. A folder that two projects
/// have counts for the first.
pub(super) fn project_root_paths(reply: &EnumerateReply) -> BTreeMap<PathBuf, String> {
    let mut paths = BTreeMap::new();
    let mut projects: Vec<_> = reply.projects.iter().collect();
    projects.sort_by_key(|project| &project.project_id);
    for project in projects {
        for root in project.root_records.iter().flatten() {
            if eligible(root) {
                paths
                    .entry(PathBuf::from(&root.root))
                    .or_insert_with(|| project.project_id.clone());
            }
        }
    }
    paths
}

pub(super) fn approved_workspace_root(workspace: &Workspace) -> Option<&str> {
    workspace.root.as_deref().filter(|_| {
        workspace
            .approval
            .as_ref()
            .is_some_and(|approval| approval.state == ApprovalState::Approved)
    })
}

pub type RegistryFuture<'a> = Pin<Box<dyn Future<Output = Result<RegistryRevision>> + Send + 'a>>;
#[doc(hidden)]
pub type RegistryBatch = (Option<EnumerateReply>, BTreeMap<String, RegistryRevision>);
#[doc(hidden)]
pub type RegistryBatchFuture<'a> = Pin<Box<dyn Future<Output = Result<RegistryBatch>> + Send + 'a>>;
pub type RegistryEnumerationFuture<'a> =
    Pin<Box<dyn Future<Output = Result<EnumerateReply>> + Send + 'a>>;
#[doc(hidden)]
pub type RegistryMembershipFuture<'a> =
    Pin<Box<dyn Future<Output = Result<Option<EnumerateReply>>> + Send + 'a>>;

pub trait ProjectRegistry: Send + Sync {
    fn snapshot_scoped<'a>(
        &'a self,
        module: &'a str,
        scope: &'a RegistryScope,
    ) -> RegistryFuture<'a>;

    /// Whether anything in the settings could answer for the project list. If
    /// not, there are no projects here, and an enumeration can only fail.
    #[doc(hidden)]
    fn provider_configured(&self) -> bool {
        true
    }

    /// Fetch membership without opening roots, for independent live tuple reads.
    #[doc(hidden)]
    fn enumerate_live(&self) -> RegistryEnumerationFuture<'_> {
        Box::pin(async {
            Err(unavailable(
                "project registry cannot enumerate live projects",
            ))
        })
    }

    /// As [`Self::enumerate_live`], for a look that repeats all the time. The
    /// list can be some minutes old as long as no project was added, removed or
    /// approved. What the provider reads from the disk for it, such as whether a
    /// folder is still the same one, can change in that time. So whoever applies
    /// or delivers settings doesn't use this.
    #[doc(hidden)]
    fn enumerate_for_poll(&self) -> RegistryEnumerationFuture<'_> {
        self.enumerate_live()
    }

    /// The membership for a look that repeats all the time, as old as
    /// [`Self::enumerate_for_poll`] allows. `None` when this registry has no
    /// list of its projects, so there is nothing to compare.
    #[doc(hidden)]
    fn membership_for_poll(&self) -> RegistryMembershipFuture<'_> {
        Box::pin(async move {
            let nothing = BTreeMap::new();
            Ok(self.capture_batch(&nothing).await?.0)
        })
    }

    /// Capture several modules against one complete enumeration when the
    /// registry supplies it. Empty scopes request membership alone, without
    /// opening any roots. Root I/O is independent of the runtime owner.
    #[doc(hidden)]
    fn capture_batch<'a>(
        &'a self,
        scopes: &'a BTreeMap<String, RegistryScope>,
    ) -> RegistryBatchFuture<'a> {
        Box::pin(async move {
            let mut revisions = BTreeMap::new();
            for (module, scope) in scopes {
                revisions.insert(module.clone(), self.snapshot_scoped(module, scope).await?);
            }
            Ok((None, revisions))
        })
    }

    fn snapshot<'a>(
        &'a self,
        module: &'a str,
        affected: &'a BTreeSet<String>,
    ) -> RegistryFuture<'a> {
        Box::pin(async move {
            let scope = RegistryScope {
                projects: affected.clone(),
                ..RegistryScope::default()
            };
            self.snapshot_scoped(module, &scope).await
        })
    }

    #[doc(hidden)]
    fn root_io_health(&self) -> Option<subc_control::config::ConfigRootIo> {
        None
    }

    #[doc(hidden)]
    fn root_io(&self) -> Option<&RootIoPool> {
        None
    }

    fn recheck<'a>(
        &'a self,
        saved: &'a RegistryRevision,
        scope: &'a RegistryScope,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>> {
        Box::pin(async move {
            let mut scope = scope.clone();
            scope.capture = CaptureLayers::Targets;
            let current = self.snapshot_scoped(&saved.module, &scope).await?;
            saved.recheck(&current, &scope)
        })
    }
}

#[cfg(test)]
pub(crate) struct OfflineProjectRegistry;
#[cfg(test)]
impl ProjectRegistry for OfflineProjectRegistry {
    fn snapshot_scoped<'a>(&'a self, _: &'a str, _: &'a RegistryScope) -> RegistryFuture<'a> {
        Box::pin(async { Err(unavailable("entorhinal is not registered")) })
    }
}

#[cfg(test)]
mod tests;
