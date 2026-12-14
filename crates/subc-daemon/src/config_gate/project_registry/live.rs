//! One live polling pass over a single registry enumeration.

use super::{
    layers::{live_layer, live_layer_directory, LiveLayer},
    *,
};
use std::{
    collections::VecDeque,
    ffi::OsString,
    sync::Mutex,
    time::{Duration, Instant},
};
use tokio::task::JoinSet;

pub(in crate::config_gate) type ProjectKey = (String, String);
type Probes = BTreeMap<String, Arc<RootProbe>>;
type Allowed = BTreeMap<String, Vec<Option<RegistryFileId>>>;
type Ready = (ProjectKey, Result<RegistryRevision>);
type RootResult = std::result::Result<Probes, RootIoError>;
type CompletedRoot = (PathBuf, Vec<ProjectKey>, RootResult);
type RootLayers = BTreeMap<String, Arc<LiveLayer>>;

/// A registry entry and the exact versions observed at its authorized roots.
#[derive(Clone)]
pub(in crate::config_gate) struct ProjectInputVersion {
    entry: RegistryProject,
    layers: Vec<Arc<LiveLayer>>,
}

impl PartialEq for ProjectInputVersion {
    fn eq(&self, other: &Self) -> bool {
        self.entry == other.entry
            && self.layers.len() == other.layers.len()
            && self
                .layers
                .iter()
                .zip(&other.layers)
                .all(|(a, b)| Arc::ptr_eq(a, b))
    }
}

impl RegistryRevision {
    pub(in crate::config_gate) fn matches_live_input(
        &self,
        id: &str,
        previous: &ProjectInputVersion,
    ) -> bool {
        let Ok(entry) = self.project(id) else {
            return false;
        };
        entry == &previous.entry
            && !self.metadata_errors.contains_key(id)
            && entry.roots().zip(&previous.layers).all(|(root, old)| {
                self.live_layer_version(root)
                    .is_some_and(|new| Arc::ptr_eq(old, new))
            })
    }

    fn live_layer_version(&self, root: &RegistryRoot) -> Option<&Arc<LiveLayer>> {
        self.opened_root(root, false)
            .ok()?
            .live_layer
            .as_ref()?
            .as_ref()
            .ok()
    }

    pub(in crate::config_gate) fn live_input_version(
        &self,
        id: &str,
    ) -> Option<ProjectInputVersion> {
        let entry = self.project(id).ok()?;
        if self.metadata_errors.contains_key(id) {
            return None;
        }
        let layers = entry
            .roots()
            .map(|root| self.live_layer_version(root).cloned())
            .collect::<Option<_>>()?;
        Some(ProjectInputVersion {
            entry: entry.clone(),
            layers,
        })
    }
}

#[derive(Default)]
pub(in crate::config_gate) struct LiveLayerCache {
    roots: Mutex<BTreeMap<PathBuf, (Instant, Arc<RootLayers>)>>,
    #[cfg(test)]
    pub(in crate::config_gate) reads: std::sync::atomic::AtomicUsize,
}

impl LiveLayerCache {
    #[cfg(test)]
    pub(in crate::config_gate) fn clear(&self) {
        self.roots.lock().unwrap().clear();
    }

    fn prune(&self) {
        // A tuple may be shared by the watch and delivery poll. Keep recent
        // inputs across both scans without retaining departed projects forever.
        self.roots
            .lock()
            .unwrap()
            .retain(|_, (used, _)| used.elapsed() < Duration::from_secs(30));
    }
}

#[derive(Default)]
struct RootWork {
    allowed: Allowed,
    readers: Vec<ProjectKey>,
}

struct Pending {
    revision: RegistryRevision,
    remaining: usize,
    probes: BTreeMap<PathBuf, Arc<RootProbe>>,
}

/// `next` yields a module/project key and its registry revision as soon as
/// that project's roots are observed. Roots are submitted only once per tick,
/// even across modules sharing a repository.
pub(in crate::config_gate) struct LiveProjectCapture<'a> {
    pool: &'a RootIoPool,
    unscheduled: VecDeque<(PathBuf, RootWork)>,
    pending: BTreeMap<ProjectKey, Pending>,
    ready: VecDeque<Ready>,
    jobs: JoinSet<CompletedRoot>,
    cache: Arc<LiveLayerCache>,
}

impl<'a> LiveProjectCapture<'a> {
    pub(in crate::config_gate) fn new(
        pool: &'a RootIoPool,
        reply: &EnumerateReply,
        requested: impl IntoIterator<Item = ProjectKey>,
        cache: Arc<LiveLayerCache>,
    ) -> Self {
        cache.prune();
        let mut roots = BTreeMap::<PathBuf, RootWork>::new();
        let mut pending = BTreeMap::new();
        let mut ready = VecDeque::new();
        let registered: BTreeSet<_> = reply
            .projects
            .iter()
            .map(|p| p.project_id.as_str())
            .collect();
        let mut revisions = BTreeMap::new();
        for key in requested {
            let (module, id) = &key;
            let revision = validate_module(module).and_then(|()| {
                // Root records are per project, not per module. Parse them
                // once, then give each reader its own module and root probes.
                let mut revision = revisions
                    .entry(id.clone())
                    .or_insert_with(|| {
                        RegistryRevision::parse_enumeration(
                            reply,
                            module,
                            &registered
                                .contains(id.as_str())
                                .then(|| id.clone())
                                .into_iter()
                                .collect(),
                        )
                    })
                    .clone()?;
                revision.module.clone_from(module);
                Ok(revision)
            });
            let revision = match revision {
                Ok(revision) => revision,
                Err(error) => {
                    ready.push_back((key, Err(error)));
                    continue;
                }
            };
            let mut unique = BTreeSet::new();
            if !revision.metadata_errors.contains_key(id) {
                for root in revision.projects.iter().flat_map(RegistryProject::roots) {
                    let work = roots.entry(root.path.clone()).or_default();
                    work.allowed
                        .entry(module.clone())
                        .or_default()
                        .push(root.file_id.clone());
                    if unique.insert(root.path.clone()) {
                        work.readers.push(key.clone());
                    }
                }
            }
            if unique.is_empty() {
                ready.push_back((key, Ok(revision)));
            } else {
                pending.insert(
                    key,
                    Pending {
                        revision,
                        remaining: unique.len(),
                        probes: BTreeMap::new(),
                    },
                );
            }
        }
        Self {
            pool,
            unscheduled: roots.into_iter().collect(),
            pending,
            ready,
            jobs: JoinSet::new(),
            cache,
        }
    }

    pub(in crate::config_gate) async fn next(&mut self) -> Option<Ready> {
        loop {
            while self.jobs.len() < self.pool.batch_slots() {
                let Some((root, work)) = self.unscheduled.pop_front() else {
                    break;
                };
                let path = root.clone();
                let cache = self.cache.clone();
                let job = self
                    .pool
                    .submit(root.clone(), move || probe(&path, work.allowed, &cache));
                match job {
                    Ok(job) => {
                        self.jobs
                            .spawn(async move { (root, work.readers, job.wait().await) });
                    }
                    Err(RootIoError::RootBusy) if !self.pool.is_charged(&root) => {
                        // Another read or write still has time to finish. Do not
                        // replace any of this root's readers' observations yet.
                        for key in &work.readers {
                            self.pending.remove(key);
                        }
                    }
                    Err(error) => self.complete(root, work.readers, Err(error)),
                }
            }
            if let Some(ready) = self.ready.pop_front() {
                return Some(ready);
            }
            match self.jobs.join_next().await? {
                Ok((root, readers, result)) => self.complete(root, readers, result),
                Err(error) => tracing::warn!(%error, "live configuration root wait stopped"),
            }
        }
    }

    fn complete(&mut self, root: PathBuf, readers: Vec<ProjectKey>, result: RootResult) {
        let probes = result.map_err(|error| Arc::new(Err(RootCheckFailure::Pool(error))));
        for key in readers {
            let Some(pending) = self.pending.get_mut(&key) else {
                continue;
            };
            let probe = match &probes {
                Ok(probes) => &probes[&key.0],
                Err(error) => error,
            };
            pending.probes.insert(root.clone(), probe.clone());
            pending.remaining -= 1;
            if pending.remaining == 0 {
                let Pending {
                    mut revision,
                    probes,
                    ..
                } = self
                    .pending
                    .remove(&key)
                    .expect("completed tuple was pending");
                revision.set_opened(probes);
                self.ready.push_back((key, Ok(revision)));
            }
        }
    }
}

fn probe(root: &Path, allowed: Allowed, cache: &LiveLayerCache) -> Probes {
    let opened = open_root(root, None, &[]);
    let directory = opened
        .as_ref()
        .ok()
        .filter(|root| {
            allowed
                .values()
                .flatten()
                .any(|id| id.as_ref().is_none_or(|id| id == &root.id))
        })
        .map(|root| live_layer_directory(&root.handle));
    let previous = cache
        .roots
        .lock()
        .unwrap()
        .get(root)
        .map(|(_, layers)| layers.clone());
    let mut current = RootLayers::new();
    let probes: Probes = allowed
        .into_iter()
        .map(|(module, allowed)| {
            let probe = match &opened {
                Ok(opened) => {
                    let layer = allowed
                        .iter()
                        .any(|expected| expected.as_ref().is_none_or(|id| id == &opened.id))
                        .then(|| {
                            let directory = directory
                                .as_ref()
                                .expect("opened root was probed")
                                .as_ref()
                                .map_err(Clone::clone)?;
                            let layer = live_layer(
                                directory.as_ref().map(|(dir, id)| (dir, id)),
                                &OsString::from(format!("{module}.jsonc")),
                                previous.as_ref().and_then(|layers| layers.get(&module)),
                                || {
                                    #[cfg(test)]
                                    cache
                                        .reads
                                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                },
                            )?;
                            current.insert(module.clone(), layer.clone());
                            Ok(layer)
                        });
                    Ok(OpenedRoot {
                        id: opened.id.clone(),
                        handle: opened.handle.clone(),
                        layer: None,
                        live_layer: layer,
                    })
                }
                Err(error) => Err(error.clone()),
            };
            (module, Arc::new(probe))
        })
        .collect();
    if let Some(previous) = previous {
        // A delivery scan is usually narrower than a watch scan.
        for (module, layer) in previous.iter() {
            if !probes.contains_key(module) {
                current.insert(module.clone(), layer.clone());
            }
        }
    }
    cache
        .roots
        .lock()
        .unwrap()
        .insert(root.to_owned(), (Instant::now(), Arc::new(current)));
    probes
}
