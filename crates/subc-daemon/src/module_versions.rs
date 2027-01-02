//! Installed and running program versions are observed off the control path.

use std::{
    collections::{BTreeMap, VecDeque},
    fs::File,
    io::Read as _,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use serde::Deserialize;
use subc_control::SupervisorEntry;
use tokio::{
    sync::{watch, Notify},
    time::Instant,
};

use crate::{
    config_gate::{settings_fingerprint::FileVersion, standard},
    program_digests::PROGRAM_DIGESTS,
    supervise::{ModuleSpec, ModuleStatus, SupervisorHandle},
};

const MAX_RECEIPT_BYTES: u64 = 16 * 1024 * 1024;
const MAX_PROGRAM_BYTES: u64 = 512 * 1024 * 1024;
const DIGEST_LIMIT: usize = 256;
const POLL_INTERVAL: Duration = Duration::from_secs(30);
const LIST_REFRESH_AGE: Duration = Duration::from_secs(2);

#[derive(Clone)]
pub(crate) struct View {
    published: watch::Receiver<Arc<Versions>>,
    requested: Arc<Notify>,
}

impl View {
    fn channel(initial: Versions) -> (watch::Sender<Arc<Versions>>, Self) {
        let (publish, published) = watch::channel(Arc::new(initial));
        (
            publish,
            Self {
                published,
                requested: Arc::default(),
            },
        )
    }

    pub(crate) fn snapshot(&self) -> Arc<Versions> {
        let current = Arc::clone(&self.published.borrow());
        if current
            .sampled_at
            .is_some_and(|at| at.elapsed() >= LIST_REFRESH_AGE)
        {
            self.requested.notify_one();
        }
        current
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
struct Release {
    version: String,
    component: String,
    sha256: String,
}

#[derive(Deserialize)]
struct Receipt {
    mutations: Vec<Mutation>,
}

#[derive(Deserialize)]
struct Mutation {
    kind: String,
    path: PathBuf,
    #[serde(flatten)]
    release: Option<Release>,
}

pub(crate) struct Process {
    pub(crate) generation: u64,
    pub(crate) pid: u32,
    pub(crate) start: u64,
    pub(crate) path: PathBuf,
    #[cfg(any(target_os = "macos", windows))]
    pub(crate) identity: Option<crate::provenance::SpawnedFileIdentity>,
    #[cfg(target_os = "linux")]
    pub(crate) image_at_start: Option<subc_os::FileIdentity>,
}

type Spawn = (u64, u32);

impl Process {
    fn key(&self) -> Spawn {
        (self.generation, self.pid)
    }

    fn runs(&self, file: &File) -> bool {
        #[cfg(target_os = "linux")]
        {
            let Ok(expected) = subc_os::retained_file_identity(file) else {
                return false;
            };
            // The credential vault hides its program file from everybody. What the service
            // recorded when it started the process then counts.
            if self.image_at_start == Some(expected)
                && crate::supervise::hides_image(self.pid, self.start)
            {
                return true;
            }
            subc_os::Process::open(self.pid)
                .ok()
                .flatten()
                .and_then(|process| process.observe())
                .is_some_and(|seen| {
                    seen.start_time == self.start && seen.executable == Some(expected)
                })
        }
        #[cfg(target_os = "macos")]
        {
            // Use the same spawn-time inode as pending_reload.image so that a replacement is not reported as the running version.
            crate::provenance::process_start_time(self.pid) == Some(self.start)
                && self.identity.as_ref().is_some_and(|identity| {
                    subc_os::retained_file_identity(file).is_ok_and(|seen| {
                        seen.device == identity.device && seen.inode == identity.inode
                    })
                })
        }
        #[cfg(windows)]
        {
            self.identity
                .as_ref()
                .and_then(|identity| identity.windows_image.as_ref())
                .is_some_and(|image| {
                    image.start_time() == self.start
                        && image.process().pid() == self.pid
                        && matches!(image.runs_file(file), Ok(true))
                })
        }
    }
}

#[derive(Default)]
pub(crate) struct Versions {
    rows: BTreeMap<String, Row>,
    sampled_at: Option<Instant>,
}

struct Row {
    program: PathBuf,
    installed: Release,
    running: Option<(Spawn, Release)>,
}

impl Versions {
    pub(crate) fn apply(
        &self,
        entry: &mut SupervisorEntry,
        status: &ModuleStatus,
        spec: &ModuleSpec,
    ) {
        if spec.script.is_some() {
            return;
        }
        let Some(row) = self
            .rows
            .get(&entry.module_id)
            .filter(|row| row.program == spec.program)
        else {
            return;
        };
        let running = if status.process_alive {
            let Some((_, running)) = row.running.as_ref().filter(|(key, _)| {
                status
                    .pid
                    .is_some_and(|pid| *key == (status.spawn_generation, pid))
            }) else {
                return;
            };
            if running.version != row.installed.version {
                entry.installed_version = Some(row.installed.version.clone());
            }
            running
        } else {
            &row.installed
        };
        entry.version = Some(running.version.clone());
        if let Some(component) = supplier(&entry.module_id, &running.component) {
            entry.comes_with = Some(component.to_owned());
        }
    }
}

/// The component whose release carries the program, unless that's the module's own.
/// The receipt names the component that a program was installed with. The adapter for
/// local MCP servers is installed with Service Connections, but every CortexKit release
/// brings it, and its updates come from there.
fn supplier<'a>(module: &str, component: &'a str) -> Option<&'a str> {
    let released = standard::module(module).map_or(component, |entry| entry.component);
    let owns_component = module == released || (released != "core" && released == component);
    (!owns_component).then_some(released)
}

pub(crate) fn watch(receipt: PathBuf, supervisor: SupervisorHandle) -> View {
    let (publish, view) = View::channel(Versions::default());
    let changed = supervisor.version_wake();
    let requested = Arc::clone(&view.requested);
    tokio::spawn(async move {
        let mut observer = Observer::new(receipt);
        loop {
            let supervisor = supervisor.clone();
            let Ok((next, mut versions)) = tokio::task::spawn_blocking(move || {
                let versions = observer.sample(&supervisor);
                (observer, versions)
            })
            .await
            else {
                return;
            };
            observer = next;
            let sampled_at = Instant::now();
            versions.sampled_at = Some(sampled_at);
            if publish.send(Arc::new(versions)).is_err() {
                return;
            }
            if !wait_for_refresh(&publish, &changed, &requested, sampled_at).await {
                return;
            }
        }
    });
    view
}

async fn wait_for_refresh(
    publish: &watch::Sender<Arc<Versions>>,
    changed: &Notify,
    requested: &Notify,
    sampled_at: Instant,
) -> bool {
    loop {
        tokio::select! {
            _ = publish.closed() => return false,
            _ = changed.notified() => return true,
            _ = tokio::time::sleep_until(sampled_at + POLL_INTERVAL) => return true,
            _ = requested.notified() => {
                // A request sent during the previous sample need not start a second one.
                if sampled_at.elapsed() >= LIST_REFRESH_AGE {
                    return true;
                }
            }
        }
    }
}

struct Observer {
    receipt: PathBuf,
    receipt_version: Option<FileVersion>,
    installed: BTreeMap<PathBuf, Option<Release>>,
    running: BTreeMap<String, (Spawn, Release)>,
    digests: VecDeque<(FileVersion, String)>,
    #[cfg(test)]
    reads: ReadCounts,
}

struct DiskProgram {
    file: File,
    path: PathBuf,
    release: Release,
}

impl Observer {
    fn new(receipt: PathBuf) -> Self {
        Self {
            receipt,
            receipt_version: None,
            installed: BTreeMap::new(),
            running: BTreeMap::new(),
            digests: VecDeque::new(),
            #[cfg(test)]
            reads: ReadCounts::default(),
        }
    }

    fn refresh_receipt(&mut self) {
        #[cfg(test)]
        {
            self.reads.receipt_checks += 1;
        }
        let version = FileVersion::at_path(&self.receipt).ok().flatten();
        if version == self.receipt_version {
            return;
        }
        self.installed.clear();
        self.receipt_version = None;
        let Some(version) = version.filter(|version| version.len() <= MAX_RECEIPT_BYTES) else {
            return;
        };
        #[cfg(test)]
        {
            self.reads.receipt_reads += 1;
        }
        let Ok(file) = subc_os::open_regular_nofollow(&self.receipt) else {
            return;
        };
        if FileVersion::from_handle(&file).ok().as_ref() != Some(&version) {
            return;
        }
        let receipt = serde_json::from_reader::<_, Receipt>((&file).take(MAX_RECEIPT_BYTES));
        if FileVersion::at_path(&self.receipt).ok().flatten().as_ref() != Some(&version) {
            return;
        }
        self.receipt_version = Some(version);
        if let Ok(receipt) = receipt {
            for entry in receipt.mutations {
                if matches!(entry.kind.as_str(), "managed-binary" | "binary-placement") {
                    // A second claim for one path cannot tell us which release placed it.
                    self.installed
                        .entry(entry.path)
                        .and_modify(|release| *release = None)
                        .or_insert(entry.release.filter(|release| {
                            !release.version.is_empty() && !release.component.is_empty()
                        }));
                }
            }
        }
    }

    fn disk_release(&mut self, module: &str, path: &Path) -> Option<DiskProgram> {
        let release = self.installed.get(path)?.as_ref()?.clone();
        #[cfg(test)]
        {
            self.reads.program_opens += 1;
        }
        let (resolved, file) = self.open_program(module, path)?;
        let version = FileVersion::from_handle(&file).ok()?;
        if self.digest(&file, &version)? != release.sha256 {
            return None;
        }
        let unchanged = if resolved == path {
            FileVersion::at_path(path).ok().flatten().as_ref() == Some(&version)
        } else {
            // Check both the link destination and the version behind it; either can change during the read.
            self.open_program(module, path)
                .is_some_and(|(current, file)| {
                    current == resolved
                        && FileVersion::from_handle(&file).ok().as_ref() == Some(&version)
                })
        };
        unchanged.then_some(DiskProgram {
            file,
            path: resolved,
            release,
        })
    }

    fn open_program(&self, module: &str, path: &Path) -> Option<(PathBuf, File)> {
        #[cfg(any(target_os = "macos", all(test, unix)))]
        if let Some(data) = self.receipt.parent() {
            if path
                .parent()
                .is_some_and(|parent| parent == data.join("bin"))
            {
                let resolved = data
                    .canonicalize()
                    .ok()?
                    .join("bin")
                    .join(path.file_name()?);
                if let Ok(file) = subc_os::open_regular_nofollow_all(&resolved) {
                    return Some((resolved, file));
                }
                return crate::program_place::Installed {
                    data,
                    module,
                    started_by: path,
                }
                .app_file();
            }
        }
        #[cfg(not(any(target_os = "macos", all(test, unix))))]
        let _ = module;
        subc_os::open_regular_nofollow(path)
            .ok()
            .map(|file| (path.to_owned(), file))
    }

    fn digest(&mut self, file: &File, version: &FileVersion) -> Option<String> {
        if version.len() > MAX_PROGRAM_BYTES {
            return None;
        }
        if let Some((_, digest)) = self.digests.iter().find(|(seen, _)| seen == version) {
            return Some(digest.clone());
        }
        #[cfg(test)]
        {
            self.reads.digest_attempts += 1;
        }
        let bytes = PROGRAM_DIGESTS
            .known_or_read(file, MAX_PROGRAM_BYTES, &|| Ok(()))
            .ok()?;
        if FileVersion::from_handle(file).ok().as_ref() != Some(version) {
            return None;
        }
        let digest = bytes.hex_digest();
        if self.digests.len() == DIGEST_LIMIT {
            self.digests.pop_front();
        }
        self.digests.push_back((version.clone(), digest.clone()));
        Some(digest)
    }

    fn confirms(&mut self, process: &Process, file: &File, release: &Release) -> bool {
        if process.runs(file) {
            return true;
        }
        #[cfg(target_os = "linux")]
        {
            // Reinstalling identical bytes can replace the inode without changing the running release.
            let Ok(running) = File::open(format!("/proc/{}/exe", process.pid)) else {
                return false;
            };
            if crate::provenance::process_start_time(process.pid) != Some(process.start) {
                return false;
            }
            FileVersion::from_handle(&running)
                .ok()
                .and_then(|version| self.digest(&running, &version))
                .is_some_and(|digest| digest == release.sha256)
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = release;
            false
        }
    }

    fn sample(&mut self, supervisor: &SupervisorHandle) -> Versions {
        self.refresh_receipt();
        let mut rows = BTreeMap::new();
        let mut running = std::mem::take(&mut self.running);
        for module in supervisor.list() {
            let process = module.version_process();
            let previous = running.remove(module.module_id()).filter(|(key, _)| {
                process
                    .as_ref()
                    .is_some_and(|process| *key == process.key())
            });
            let Ok((spec, _)) = module.configuration() else {
                continue;
            };
            let Some(disk) = spec
                .script
                .is_none()
                .then(|| self.disk_release(&spec.module_id, &spec.program))
                .flatten()
            else {
                // A missing receipt or manual replacement hides the row, but does
                // not change what an already measured process started from.
                if let Some(previous) = previous {
                    self.running.insert(spec.module_id, previous);
                }
                continue;
            };
            let running = previous.or_else(|| {
                let process = process?;
                let release = if self.confirms(&process, &disk.file, &disk.release) {
                    disk.release.clone()
                } else if process.path != spec.program && process.path != disk.path {
                    let old = self.disk_release(&spec.module_id, &process.path)?;
                    self.confirms(&process, &old.file, &old.release)
                        .then_some(old.release)?
                } else {
                    return None;
                };
                Some((process.key(), release))
            });
            if let Some(running) = &running {
                self.running.insert(spec.module_id.clone(), running.clone());
            }
            rows.insert(
                spec.module_id,
                Row {
                    program: spec.program,
                    installed: disk.release,
                    running,
                },
            );
        }
        Versions {
            rows,
            sampled_at: None,
        }
    }
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct ReadCounts {
    receipt_checks: usize,
    receipt_reads: usize,
    program_opens: usize,
    digest_attempts: usize,
}

#[cfg(test)]
mod tests;
