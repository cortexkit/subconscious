//! Probe cgroups persist as launch fences even if the daemon exits mid-probe.

use super::{ChildRoster, Supervisor};
use sha2::{Digest, Sha256};
use std::{
    fs, io,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    time::Duration,
};
use subc_cgroup::{KillOutcome, Placement};

// Placement escapes the slash into one directory component. Module IDs
// cannot contain a slash, so an ordinary module can never use this namespace.
const NAMESPACE: &str = "manifest-probes/";

pub(crate) fn module_key(module_id: &str) -> String {
    format!("{:x}", Sha256::digest(module_id.as_bytes()))
}

fn is_module_key(name: &str) -> bool {
    name.len() == 64
        && name
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn owned_path(placement: &Placement, path: &Path) -> io::Result<Option<PathBuf>> {
    let Some(path) = placement.existing_module_path(path)? else {
        return Ok(None);
    };
    match fs::symlink_metadata(&path) {
        Ok(metadata) if metadata.is_dir() && metadata.uid() == subc_os::effective_uid() => {
            Ok(Some(path))
        }
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "manifest probe cgroup is not owned by the daemon user",
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn namespace(placement: &Placement) -> io::Result<PathBuf> {
    let path = placement.module_path(NAMESPACE)?;
    // Canonicalize only the parent. Placement must reject a symlink at the
    // namespace itself instead of treating its destination as the probe root.
    let canonical = path
        .parent()
        .expect("placed cgroup has a parent")
        .canonicalize()?
        .join(path.file_name().expect("placed cgroup has a name"));
    owned_path(placement, &canonical)?
        .ok_or_else(|| io::Error::other("manifest probe cgroup namespace disappeared"))
}

pub(super) struct ProbeCgroup {
    placement: Placement,
    path: PathBuf,
}

impl ProbeCgroup {
    pub(super) fn create(placement: &Placement, id: &str) -> io::Result<Self> {
        subc_protocol::manifest::validate_module_id(id).map_err(io::Error::other)?;
        let path = namespace(placement)?.join(module_key(id));
        // Never join an existing leaf; an older probe may still own it.
        fs::create_dir(&path)?;
        Ok(Self {
            placement: placement.clone(),
            path,
        })
    }

    pub(super) fn install(
        placement: Option<&Placement>,
        id: &str,
        command: &mut tokio::process::Command,
    ) -> io::Result<Option<Self>> {
        let Some(placement) = placement else {
            return Ok(None);
        };
        let group = Self::create(placement, id)?;
        subc_cgroup::apply(command, &group.path)?;
        Ok(Some(group))
    }

    pub(super) fn kill(&self) {
        if matches!(owned_path(&self.placement, &self.path), Ok(Some(_))) {
            match subc_cgroup::kill_path(&self.placement, &self.path) {
                KillOutcome::Killed | KillOutcome::NotPlaced => {}
                outcome => {
                    tracing::warn!(path = %self.path.display(), ?outcome, "could not kill manifest probe cgroup")
                }
            }
        }
    }

    pub(super) fn empty(&self) -> bool {
        match owned_path(&self.placement, &self.path) {
            Ok(None) => true,
            Ok(Some(path)) => matches!(crate::cgroup_recovery::populated(&path), Ok(false)),
            Err(_) => false,
        }
    }
}

impl Drop for ProbeCgroup {
    fn drop(&mut self) {
        // A populated cgroup cannot be removed. Its name is enough for the
        // replacement daemon to recover the fence even after a hard exit.
        self.kill();
        if self.empty() && owned_path(&self.placement, &self.path).is_ok_and(|path| path.is_some())
        {
            let _ = crate::cgroup_recovery::remove_empty(&self.placement, &self.path);
        }
    }
}

impl Supervisor {
    pub(crate) async fn recover_catalog_probes(&self) -> io::Result<()> {
        if let Some(placement) = &self.cgroup_placement {
            recover(
                placement,
                &self.child_roster,
                Duration::from_secs(2),
                ProbeCgroup::kill,
            )
            .await?;
        }
        Ok(())
    }
}

async fn recover(
    placement: &Placement,
    roster: &ChildRoster,
    budget: Duration,
    kill: impl Fn(&ProbeCgroup),
) -> io::Result<()> {
    let root = namespace(placement)?;
    let mut groups = Vec::new();
    for entry in fs::read_dir(&root)? {
        let entry = entry?;
        let Some(key) = entry
            .file_name()
            .into_string()
            .ok()
            .filter(|name| is_module_key(name))
        else {
            continue;
        };
        if !entry.file_type()?.is_dir() {
            continue;
        }
        if let Some(path) = owned_path(placement, &entry.path())? {
            groups.push((
                key,
                ProbeCgroup {
                    placement: placement.clone(),
                    path,
                },
            ));
        }
    }
    for (_, group) in &groups {
        if !group.empty() {
            kill(group);
        }
    }
    let deadline = tokio::time::Instant::now() + budget;
    while groups.iter().any(|(_, group)| !group.empty()) && tokio::time::Instant::now() < deadline {
        tokio::time::sleep_until(
            (tokio::time::Instant::now() + Duration::from_millis(10)).min(deadline),
        )
        .await;
    }
    for (key, group) in groups {
        if !group.empty() {
            roster.retain_recovered_catalog_probe(key, move || group.empty());
        }
    }
    // Do not leave an empty namespace on a daemon that has never probed.
    // If any recovered fence still owns a leaf, removal will fail harmlessly.
    let _ = placement.remove_path(&root);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn catalog_probe_startup_recovers_only_the_reserved_namespace() {
        let scratch = cortexkit_test_support::ScratchDir::new("probe-cgroup-recovery-paths");
        // A scratch placement lets this test check path selection and fence
        // discovery even when the runner cannot delegate a kernel cgroup.
        fs::write(scratch.join("cgroup.procs"), b"").unwrap();
        let placement = subc_cgroup::prepare_at(scratch.path()).unwrap().unwrap();
        let ordinary = placement.module_path("manifest-probes").unwrap();
        fs::write(ordinary.join("cgroup.kill"), b"0").unwrap();
        let group = ProbeCgroup::create(&placement, "waiting-module").unwrap();
        fs::write(group.path.join("cgroup.kill"), b"0").unwrap();
        fs::write(group.path.join("cgroup.events"), b"populated 1\n").unwrap();

        let roster = ChildRoster::default();
        recover(&placement, &roster, Duration::ZERO, ProbeCgroup::kill)
            .await
            .unwrap();
        assert_eq!(fs::read(ordinary.join("cgroup.kill")).unwrap(), b"0");
        assert_eq!(fs::read(group.path.join("cgroup.kill")).unwrap(), b"1");
        assert!(roster.previous_instance("waiting-module").is_some());
        assert!(roster.previous_instance("other-module").is_none());
        fs::write(group.path.join("cgroup.events"), b"populated 0\n").unwrap();
        assert!(roster.previous_instance("waiting-module").is_none());
    }

    #[tokio::test]
    async fn catalog_probe_startup_recovers_only_the_populated_modules_launch_fence() {
        use super::super::{
            cgroup_reap_tests::KernelCgroup, ModuleSpec, ModuleState, RestartPolicy,
        };
        use std::sync::Arc;
        use subc_control::ModuleProtocol;

        let Some(kernel) = KernelCgroup::new("catalog-probe-recovery") else {
            return;
        };
        let scratch = cortexkit_test_support::ScratchDir::new("catalog-probe-recovery");
        let env = ["XDG_DATA_HOME", "XDG_RUNTIME_DIR", "XDG_CONFIG_HOME"];
        let group = ProbeCgroup::create(&kernel.placement, "waiting-module").unwrap();
        let mut command = tokio::process::Command::new("/bin/sleep");
        command.arg("30").kill_on_drop(true);
        for key in env {
            command.env(key, scratch.path());
        }
        subc_cgroup::apply(&mut command, &group.path).unwrap();
        let mut helper = subc_os::child_spawn::tokio_spawn(&mut command).unwrap();
        assert!(
            !group.empty(),
            "expected a helper in the previous daemon's cgroup"
        );

        let supervisor = Supervisor::new_for_test(
            Arc::new(crate::Registry::default()),
            RestartPolicy::default(),
        )
        .with_cgroup_placement(Some(kernel.placement.clone()));
        // Leave the real helper in place to model a kill that could not empty
        // the cgroup within the startup budget. Never target other processes.
        recover(
            &kernel.placement,
            &supervisor.child_roster,
            Duration::ZERO,
            |group| {
                assert_eq!(
                    group.path.file_name().unwrap(),
                    module_key("waiting-module").as_str()
                );
            },
        )
        .await
        .unwrap();
        let spec = |id: &str| ModuleSpec {
            module_id: id.into(),
            program: "/bin/sleep".into(),
            args: vec!["30".into()],
            script: None,
            env: env
                .into_iter()
                .map(|key| (key.into(), scratch.path().to_string_lossy().into_owned()))
                .collect(),
            reserved: false,
            reserved_prefixes: vec![],
            protocol: ModuleProtocol::None,
            overlap: Default::default(),
            carry_containment: false,
        };
        let waiting = supervisor
            .supervise_configured(spec("waiting-module"), true)
            .unwrap();
        let status = waiting.status().unwrap();
        assert_eq!(status.waiting_for_previous_pid, Some(0));
        assert!(!status.process_alive);
        let other = supervisor
            .supervise_configured(spec("other-module"), true)
            .unwrap();
        assert_eq!(other.status().unwrap().state, ModuleState::Running);
        assert!(other.status().unwrap().process_alive);

        helper.kill().await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while !waiting.status().unwrap().process_alive {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the module must launch when its recovered fence empties");
        waiting.stop().await.unwrap();
        other.stop().await.unwrap();
    }
}
