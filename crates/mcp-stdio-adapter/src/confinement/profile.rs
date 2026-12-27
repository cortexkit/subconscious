//! Describes one server's confinement for the launcher: writes only to its
//! folders, its temporary folder and the package caches; reads open except
//! private places; networking kept or switched off.

use std::{
    io,
    path::{Path, PathBuf},
};

use cortexkit_sandbox::{NetworkPolicy, ReadPolicy, SandboxProfile};

use super::{Confinement, Refusal};
use crate::sandbox_lists;

const UNRESOLVED: Refusal = Refusal::SandboxFailed("private_paths_unresolved");
const PROTECTED: Refusal = Refusal::SandboxFailed("folder_protected");

/// The parts of a profile that come from the server's entry.
pub(crate) struct ServerPlaces<'a> {
    /// The selected folders, resolved.
    pub(crate) folders: &'a [PathBuf],
    /// The server's private temporary folder, resolved.
    pub(crate) temporary: &'a Path,
    /// The adapter's data folder, which holds every server's temporary folder.
    pub(crate) adapter_data: &'a Path,
    pub(crate) network_off: bool,
}

/// Everything the profile denies, with links resolved.
struct Denied {
    /// Neither readable nor writable.
    private: Vec<PathBuf>,
    /// CortexKit's own folders, and the person's in /run/user: private except for
    /// the temporary folder.
    stores: Vec<PathBuf>,
    /// Files denied by how their names start.
    prefixes: Vec<PathBuf>,
    /// No connections to these.
    sockets: Vec<PathBuf>,
}

impl Confinement {
    /// The serialized profile. It names private places, so it goes only to the
    /// launcher and never into a log or an error.
    pub(crate) fn profile(&self, places: &ServerPlaces<'_>) -> Result<Vec<u8>, Refusal> {
        let denied = self.denied(places)?;
        // A folder inside a private place would have to reopen it.
        let protected = denied.private.iter().chain(&denied.stores);
        for folder in places.folders {
            if protected.clone().any(|place| folder.starts_with(place)) {
                return Err(PROTECTED);
            }
        }
        // The temporary folder is excepted only from CortexKit's own folders.
        if denied
            .private
            .iter()
            .any(|place| overlap(places.temporary, place))
        {
            return Err(PROTECTED);
        }
        // Landlock only adds permissions, so a writable folder can't leave out
        // CortexKit's data inside it. The launcher would refuse this as well.
        if cfg!(target_os = "linux")
            && places
                .folders
                .iter()
                .any(|folder| denied.stores.iter().any(|store| store.starts_with(folder)))
        {
            return Err(PROTECTED);
        }
        let caches = self
            .host
            .homes
            .first()
            .map(|home| sandbox_lists::package_caches(home))
            .unwrap_or_default()
            .into_iter()
            .filter_map(|cache| cache.canonicalize().ok())
            .filter(|cache| cache.is_dir())
            // A cache linked to somewhere private must not open that place.
            .filter(|cache| !protected.clone().any(|place| overlap(cache, place)))
            .collect();

        let invalid = |_| Refusal::SandboxFailed("profile_invalid");
        let mut profile = SandboxProfile::build(
            places.folders.to_vec(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            denied.private.clone(),
            Vec::new(),
            caches,
            places.temporary.to_path_buf(),
        )
        .map_err(invalid)?;
        profile.reads = ReadPolicy::AllowList;
        profile.network = if places.network_off {
            NetworkPolicy::Off
        } else {
            NetworkPolicy::Inherit
        };
        profile.scope_signals = true;
        profile.die_with_parent = true;
        profile.deny_prefixes = denied.prefixes.clone();
        profile.data_policy.deny = denied.stores.clone();
        profile.data_policy.read_allow = vec![places.temporary.to_path_buf()];
        profile.data_policy.write_allow = vec![places.temporary.to_path_buf()];
        // The launcher opens each of these once confined and starts nothing if
        // one is still readable. Only existing paths can be checked that way.
        profile.must_be_denied_after_apply = outermost(
            protected
                .filter(|place| place.canonicalize().is_ok_and(|path| path == **place))
                .cloned()
                .collect(),
        );
        self.finish(profile, denied, places)
    }

    fn denied(&self, places: &ServerPlaces<'_>) -> Result<Denied, Refusal> {
        let host = &self.host;
        let environment = |name: &str| (host.environment)(name);
        let cortexkit = sandbox_lists::cortexkit_folders(
            &host.homes,
            &environment,
            &absolute(&host.cortexkit_folders)?,
        );
        let mut private = sandbox_lists::private_paths(&host.homes, &environment);
        if let Some(file) = &host.connection_file {
            private.extend(absolute(std::slice::from_ref(file))?);
        }
        let stores = cortexkit
            .iter()
            .cloned()
            .chain([places.adapter_data.to_path_buf()])
            // The person's own folder in /run/user is closed like CortexKit's
            // folders. For the session services, bubblewrap puts an empty folder
            // over /run/user, and of the entries in it only one that's closed this
            // way is still there. Without it the launcher would look for a folder
            // that it can prove closed, find none, and start nothing.
            .chain(host.runtime_folders.iter().cloned())
            .collect::<Vec<_>>();
        let mut sockets = sandbox_lists::denied_sockets(&host.homes, &environment, &cortexkit);
        for folder in sandbox_lists::socket_folders(&host.homes, &environment, &cortexkit) {
            sockets.extend(sockets_in(&folder));
        }
        Ok(Denied {
            private: resolved(private)?,
            // Only the outermost folder of a nested pair needs a rule, and the
            // exception for the temporary folder then applies to one rule.
            stores: outermost(resolved_targets(stores)?),
            prefixes: resolved(sandbox_lists::private_name_prefixes(
                &host.homes,
                &environment,
            ))?,
            sockets: resolved(sockets)?,
        })
    }

    /// macOS: name each socket, because denying reads of a socket's folder
    /// doesn't stop a connection to it.
    #[cfg(target_os = "macos")]
    fn finish(
        &self,
        mut profile: SandboxProfile,
        denied: Denied,
        _places: &ServerPlaces<'_>,
    ) -> Result<Vec<u8>, Refusal> {
        profile.deny_writes_to_read_denied = true;
        profile.deny_process_inspection = true;
        profile.deny_authorization_services = true;
        profile.socket_deny = denied.sockets;
        // Also covers sockets the daemon creates after the server has started.
        let data = self.host.cortexkit_folders.iter().take(1).cloned();
        profile.socket_scope = resolved_targets(absolute(&sandbox_lists::runtime_folders(
            &data.collect::<Vec<_>>(),
        ))?)?
        .into_iter()
        .next()
        .map(|directory| cortexkit_sandbox::SocketScope {
            directory,
            denied_suffix: ".sock".to_string(),
            allowed: Vec::new(),
        });
        let mut rules = cortexkit_sandbox::SandboxOptionalRules::default();
        // macOS starts its ssh agent behind a socket in a folder with a random
        // name. The adapter's environment may not carry that name.
        rules
            .nested_socket_scopes
            .push(cortexkit_sandbox::NestedSocketScope::new(
                PathBuf::from("/private/tmp"),
                "com.apple.launchd.",
                "Listeners",
                Vec::new(),
            ));
        // An app that macOS opens on request runs outside the sandbox.
        rules.deny_app_launch = true;
        let envelope = rules.with_profile(&profile);
        serde_json::to_vec(&envelope).map_err(|_| Refusal::SandboxFailed("profile_invalid"))
    }

    /// Linux: bubblewrap hides what exists now, and Landlock limits writes and
    /// refuses reads of anything not granted at the start, so a private file
    /// created later stays unreadable too.
    #[cfg(not(target_os = "macos"))]
    fn finish(
        &self,
        mut profile: SandboxProfile,
        denied: Denied,
        places: &ServerPlaces<'_>,
    ) -> Result<Vec<u8>, Refusal> {
        use cortexkit_sandbox::{
            profile::read_split::{split_read_grants_with_inventory, IntendedReadGrant},
            LandlockFallback, LinuxMountPolicy,
        };

        let mut unreadable = denied.private.clone();
        unreadable.extend(denied.stores.iter().cloned());
        for prefix in &denied.prefixes {
            unreadable.push(prefix.clone());
            unreadable.extend(names_starting_with(prefix)?);
        }
        let mut expected = unreadable.clone();
        expected.extend(places.folders.iter().cloned());
        let (reads, listed) = split_read_grants_with_inventory(
            &[IntendedReadGrant {
                path: PathBuf::from("/"),
                force_children: false,
                mandatory: false,
            }],
            &unreadable,
            &mut Lister { expected },
        )
        .map_err(|_| UNRESOLVED)?;
        profile.read_allow = reads;
        profile.read_allow.push(places.temporary.to_path_buf());
        profile.read_allow_listed = listed;
        profile.read_deny.extend(
            unreadable
                .iter()
                .filter(|path| !denied.stores.contains(path))
                .cloned(),
        );

        // Bubblewrap starts the launcher a second time, after CortexKit's
        // folders are hidden, and the launcher can be installed inside them.
        if let Some(launcher) = self.launcher() {
            let launcher = launcher.canonicalize().map_err(|_| UNRESOLVED)?;
            profile.data_policy.read_allow.push(launcher);
        }
        // Without mounts nothing stops a connection to an agent's socket, so
        // never continue on Landlock alone.
        profile.landlock_fallback = LandlockFallback::Refuse;
        profile.linux_mounts = Some(LinuxMountPolicy {
            credential_masks: denied.private.into_iter().chain(denied.sockets).collect(),
            credential_mask_prefixes: denied.prefixes,
            check_mask_and_deferred_links: true,
            ..LinuxMountPolicy::default()
        });
        // The person's session services would start a program outside the sandbox.
        let mut rules = cortexkit_sandbox::SandboxOptionalRules::default();
        rules.deny_app_launch = true;
        let envelope = rules.with_profile(&profile);
        serde_json::to_vec(&envelope).map_err(|_| Refusal::SandboxFailed("profile_invalid"))
    }
}

/// Lists folders for the read rules. An entry that can't be inspected is left
/// out, which only means the server can't read it.
#[cfg(not(target_os = "macos"))]
struct Lister {
    /// Paths whose folders matter even where a parent can't be listed, such as
    /// a shared `/home` that only allows passing through.
    expected: Vec<PathBuf>,
}

#[cfg(not(target_os = "macos"))]
impl cortexkit_sandbox::profile::read_split::ReadDirectoryLister for Lister {
    fn children(
        &mut self,
        parent: &Path,
    ) -> io::Result<Vec<cortexkit_sandbox::profile::read_split::ListedReadChild>> {
        let paths: Vec<PathBuf> = match std::fs::read_dir(parent) {
            Ok(entries) => entries
                .filter_map(|entry| entry.ok().map(|entry| entry.path()))
                .collect(),
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
                let mut next: Vec<_> = self
                    .expected
                    .iter()
                    .filter_map(|path| path.strip_prefix(parent).ok()?.components().next())
                    .map(|component| parent.join(component))
                    .collect();
                next.sort_unstable();
                next.dedup();
                next
            }
            Err(error) => return Err(error),
        };
        Ok(paths
            .into_iter()
            .filter_map(|path| {
                let kind = path.symlink_metadata().ok()?.file_type();
                // The place a link leads to gets its own rule.
                (!kind.is_symlink()).then(|| {
                    cortexkit_sandbox::profile::read_split::ListedReadChild {
                        path,
                        is_dir: kind.is_dir(),
                    }
                })
            })
            .collect())
    }
}

#[cfg(not(target_os = "macos"))]
fn names_starting_with(prefix: &Path) -> Result<Vec<PathBuf>, Refusal> {
    let (Some(folder), Some(start)) = (prefix.parent(), prefix.file_name()) else {
        return Err(UNRESOLVED);
    };
    let start = start.to_string_lossy().to_lowercase();
    let entries = match std::fs::read_dir(folder) {
        Ok(entries) => entries,
        Err(error) if absent(&error) => return Ok(Vec::new()),
        Err(_) => return Err(UNRESOLVED),
    };
    let matching = entries
        .filter_map(|entry| entry.ok())
        .filter(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .to_lowercase()
                .starts_with(&start)
        })
        .map(|entry| entry.path())
        .collect();
    resolved(matching)
}

fn overlap(left: &Path, right: &Path) -> bool {
    left.starts_with(right) || right.starts_with(left)
}

/// Sockets directly inside `folder`. One that can't be listed holds none the
/// server could reach.
fn sockets_in(folder: &Path) -> Vec<PathBuf> {
    use std::os::unix::fs::FileTypeExt;

    std::fs::read_dir(folder)
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_socket()))
        .map(|entry| entry.path())
        .collect()
}

fn absolute(paths: &[PathBuf]) -> Result<Vec<PathBuf>, Refusal> {
    paths
        .iter()
        .map(|path| std::path::absolute(path).map_err(|_| UNRESOLVED))
        .collect()
}

/// Each path as given and where its links lead. Both need the rule: the link
/// could otherwise be replaced, and the file read under its real name.
fn resolved(paths: Vec<PathBuf>) -> Result<Vec<PathBuf>, Refusal> {
    let mut all = Vec::new();
    for path in paths {
        let targets = targets_of(&path, 8).map_err(|_| UNRESOLVED)?;
        if !targets.is_empty() {
            all.push(path);
            all.extend(targets);
        }
    }
    all.sort_unstable();
    all.dedup();
    Ok(all)
}

fn resolved_targets(paths: Vec<PathBuf>) -> Result<Vec<PathBuf>, Refusal> {
    let mut targets = Vec::new();
    for path in paths {
        targets.extend(targets_of(&path, 8).map_err(|_| UNRESOLVED)?);
    }
    targets.sort_unstable();
    targets.dedup();
    Ok(targets)
}

/// Where `path` leads. A missing path is resolved as far as it exists, since a
/// file created there later must already be denied under its real name.
fn targets_of(path: &Path, links_left: u8) -> io::Result<Vec<PathBuf>> {
    match path.canonicalize() {
        Ok(target) => return Ok(vec![target]),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        // Below a file nothing can exist, and what this user can't reach, a
        // server running as the same user can't reach either.
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotADirectory | io::ErrorKind::PermissionDenied
            ) =>
        {
            return Ok(Vec::new())
        }
        Err(error) => return Err(error),
    }
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return Err(io::Error::from(io::ErrorKind::InvalidInput));
    };
    let mut targets: Vec<_> = targets_of(parent, links_left)?
        .into_iter()
        .map(|parent| parent.join(name))
        .collect();
    // A link whose target is missing now, such as one to an unplugged disk.
    if let Ok(target) = std::fs::read_link(path) {
        if links_left == 0 {
            return Err(io::Error::other("too many links"));
        }
        targets.extend(targets_of(&parent.join(target), links_left - 1)?);
    }
    Ok(targets)
}

#[cfg(not(target_os = "macos"))]
fn absent(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
    )
}

/// Drop every path that lies inside another one of the list.
fn outermost(mut paths: Vec<PathBuf>) -> Vec<PathBuf> {
    paths.sort_unstable();
    paths.dedup();
    let mut kept: Vec<PathBuf> = Vec::new();
    for path in paths {
        if !kept.iter().any(|outer| path.starts_with(outer)) {
            kept.push(path);
        }
    }
    kept
}
