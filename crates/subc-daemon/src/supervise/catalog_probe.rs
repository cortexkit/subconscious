//! Run the lint manifest invocation without a registration or route endpoint.

use std::{
    collections::BTreeMap,
    ffi::{OsStr, OsString},
    io,
    path::PathBuf,
    time::Duration,
};

use sha2::{Digest, Sha256};
#[cfg(not(target_os = "macos"))]
use tokio::process::Command;
use tokio::time::Instant;

use super::{
    lock_snapshot, ModuleSpec, ModuleState, SharedSnapshot, SpawnProgramBinding,
    SupervisorRuntimeConfig,
};
use crate::{
    catalog_manifest_store::Declaration,
    fleet_lint::{probe_manifest, ManifestContainment, MANIFEST_TIMEOUT},
};
use subc_control::ModuleProtocol;

const MAX_MANIFEST_BYTES: u64 = subc_protocol::MAX_DELIVERED_FRAME_LEN as u64;
const MAX_PROGRAM_BYTES: u64 = 512 * 1024 * 1024;
const PROBE_ENV: &[&str] = &[
    "HOME",
    "USER",
    "LOGNAME",
    "PATH",
    "TMPDIR",
    "TMP",
    "TEMP",
    "XDG_DATA_HOME",
    "XDG_RUNTIME_DIR",
    "XDG_CONFIG_HOME",
    #[cfg(windows)]
    "SYSTEMROOT",
    #[cfg(windows)]
    "USERPROFILE",
    #[cfg(windows)]
    "LOCALAPPDATA",
    #[cfg(windows)]
    "APPDATA",
];

#[derive(Default)]
pub(super) struct ProbeAttempt {
    program: Option<ProbeProgram>,
    complete: bool,
    deferrals: u32,
    retry_at: Option<Instant>,
}

#[derive(PartialEq, Eq)]
struct ProbeProgram {
    path: PathBuf,
    env: [u8; 32],
}

impl ProbeAttempt {
    fn defer(&mut self, now: Instant) {
        let delay = if self.deferrals < 10 {
            let delay = Duration::from_millis(25 << self.deferrals.min(6));
            self.deferrals += 1;
            delay
        } else {
            // Contention can outlast the burst on an otherwise idle daemon.
            // Keep discovery scheduled, but stop polling the gate frequently.
            Duration::from_secs(30)
        };
        self.retry_at = Some(now + delay);
    }

    pub(super) fn retry_at(&self) -> Option<Instant> {
        self.retry_at
    }

    pub(super) async fn probe_idle(
        &mut self,
        spec: &ModuleSpec,
        runtime: &SupervisorRuntimeConfig,
        snapshot: &SharedSnapshot,
    ) {
        if spec.protocol != ModuleProtocol::Subc
            || spec.script.is_some()
            || runtime.child_roster.is_closed()
            || runtime.child_roster.catalog_probes_cancelled()
            || !runtime.registry.catalog_needs_probe(&spec.module_id)
        {
            self.retry_at = None;
            return;
        }
        let env = probe_environment(&spec.env, std::env::vars_os());
        let program = ProbeProgram {
            path: spec.program.clone(),
            env: environment_digest(&env),
        };
        if self.program.as_ref() != Some(&program) {
            *self = Self {
                program: Some(program),
                ..Self::default()
            };
        }
        if self.complete
            || self
                .retry_at
                .is_some_and(|deadline| deadline > Instant::now())
        {
            return;
        }
        self.retry_at = None;
        let token = lock_snapshot(snapshot).ok().and_then(|state| {
            (state.waiting_for_previous_pid.is_none()
                && matches!(
                    state.state,
                    ModuleState::Disabled | ModuleState::Stopped | ModuleState::Failed
                ))
            .then(|| state.catalog.as_ref().map(|observer| observer.token))
            .flatten()
        });
        let Some(token) = token else { return };
        let spec = spec.clone();
        let runtime = runtime.clone();
        // The supervisor actor is idle and owns every subsequent spawn of this
        // id. It cannot start a real launch until the probe has been reaped.
        let outcome = tokio::task::spawn_blocking(move || {
            let roster = &runtime.child_roster;
            if roster.previous_instance(&spec.module_id).is_some() {
                return ProbeOutcome::PreviousInstance;
            }
            match run(&spec, &runtime, token) {
                Ok(()) => ProbeOutcome::Complete,
                Err(error) => {
                    tracing::debug!(module_id = %spec.module_id, %error, "catalog manifest probe unavailable");
                    if error.kind() == io::ErrorKind::WouldBlock {
                        ProbeOutcome::Deferred
                    } else {
                        ProbeOutcome::Complete
                    }
                }
            }
        }).await.unwrap_or(ProbeOutcome::Complete);
        match outcome {
            ProbeOutcome::PreviousInstance => {
                self.retry_at = Some(Instant::now() + Duration::from_secs(1))
            }
            ProbeOutcome::Deferred => self.defer(Instant::now()),
            ProbeOutcome::Complete => self.complete = true,
        }
    }
}

enum ProbeOutcome {
    Complete,
    Deferred,
    PreviousInstance,
}

fn preflight_error(error: crate::config_gate::GateError) -> io::Error {
    if error.code == "config_delivery_deferred" {
        io::Error::new(io::ErrorKind::WouldBlock, error)
    } else {
        io::Error::other(error)
    }
}

fn run(spec: &ModuleSpec, runtime: &SupervisorRuntimeConfig, token: u64) -> io::Result<()> {
    let owner = runtime.config_delivery.as_ref().map(|delivery| &delivery.0);
    let admission = owner
        .map(|owner| owner.prepare_manifest_probe(spec))
        .transpose()
        .map_err(preflight_error)?;
    let approved = admission
        .as_ref()
        .and_then(|admission| admission.launch.as_ref());
    let spec = approved.map_or(spec, |program| &program.spec);
    if spec.script.is_some() {
        return Err(io::Error::other(
            "a bundled script has no standalone manifest program",
        ));
    }
    let binding = SpawnProgramBinding::capture(spec).map_err(io::Error::other)?;
    if approved.is_some_and(|program| program.image != binding.identity) {
        return Err(io::Error::other("program differs from approved executable"));
    }
    let env = probe_environment(&spec.env, std::env::vars_os());
    let env_digest = environment_digest(&env);
    let identity = program_identity(&binding, &env_digest)?;
    if super::spawn::recovery_block_error(spec, &runtime.child_roster).is_some() {
        return Ok(());
    }

    // Serialise final admission against changes to the approved entry, but do
    // not hold the module gate while waiting for the program's stdout.
    let gate = owner
        .map(|owner| owner.module_gate(&spec.module_id))
        .transpose()
        .map_err(preflight_error)?;
    let gate = gate
        .map(|gate| gate.try_lock_owned())
        .transpose()
        .map_err(|error| io::Error::new(io::ErrorKind::WouldBlock, error))?;
    if let Some((owner, admission)) = owner.zip(admission.as_ref()) {
        owner
            .check_spawn(&spec.module_id, admission)
            .map_err(preflight_error)?;
    }
    if let Some(program) = approved {
        program.validate_for_spawn().map_err(preflight_error)?;
    }
    if binding.current()
        && runtime
            .registry
            .catalog_reuse_probe(&spec.module_id, token, &identity)
    {
        return Ok(());
    }
    let declaration = run_manifest_child(spec, runtime, &binding, approved, env, gate)?
        .filter(|manifest| {
            manifest.module_id == spec.module_id
                && binding.current()
                && program_identity(&binding, &env_digest).is_ok_and(|after| after == identity)
                && approved.is_none_or(|program| program.check_files(true).is_ok())
        })
        .map(|manifest| Declaration {
            manifest,
            control_ops: vec![],
        });
    if !runtime.child_roster.catalog_probes_cancelled() {
        runtime
            .registry
            .catalog_record_probe(&spec.module_id, token, identity, declaration);
    }
    Ok(())
}

fn run_manifest_child(
    spec: &ModuleSpec,
    runtime: &SupervisorRuntimeConfig,
    binding: &SpawnProgramBinding,
    approved: Option<&crate::config_gate::program::ProgramLaunch>,
    env: BTreeMap<&str, OsString>,
    gate: Option<tokio::sync::OwnedMutexGuard<()>>,
) -> io::Result<Option<subc_protocol::manifest::ModuleManifest>> {
    let executor = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let roster = &runtime.child_roster;
    let Some(_lease) = roster.admit_catalog_probe() else {
        return Ok(None);
    };
    #[cfg(not(target_os = "macos"))]
    let mut command = Command::new(&binding.path);
    #[cfg(target_os = "macos")]
    let (mut command, privacy) = {
        let _entered = executor.enter();
        let (mut command, pending, ack) =
            super::privacy_exec::privacy_command(spec, binding, roster, approved.is_some(), None)
                .map_err(io::Error::other)?;
        let mut slots = subc_os::registration_channel::ChildDescriptorSlots::default();
        slots.acknowledgement(ack.into_descriptor())?;
        slots.install(command.as_std_mut());
        (
            command,
            pending.ok_or_else(|| io::Error::other("missing manifest exec acknowledgement"))?,
        )
    };
    command.env_clear().envs(env);
    #[cfg(unix)]
    command.process_group(0);
    #[cfg(target_os = "linux")]
    let cgroup = super::catalog_probe_cgroup::ProbeCgroup::install(
        runtime.cgroup_placement.as_ref(),
        &spec.module_id,
        &mut command,
    )?;
    #[cfg(windows)]
    let (capture, job) = {
        subc_jobobject::suspend_on_create_async(&mut command);
        (
            subc_os::ExecutableCapture::open(&binding.path)?,
            subc_jobobject::JobObject::new()?,
        )
    };
    #[cfg(any(target_os = "linux", windows))]
    let leader = std::cell::Cell::new(None);
    #[cfg(target_os = "linux")]
    let has_container_barrier = std::cell::Cell::new(cgroup.is_some());
    #[cfg(not(target_os = "linux"))]
    let has_container_barrier = std::cell::Cell::new(false);
    // On Unix, signal the group while the leader still reserves its PID, then
    // reap the leader. A delegated Linux cgroup or Windows job also reports
    // when its whole tree is empty, the same barrier as a supervised launch.
    // Plain Unix groups do not provide that barrier without risking PID reuse.
    let result = executor.block_on(probe_manifest(
        command,
        MANIFEST_TIMEOUT,
        Some(MAX_MANIFEST_BYTES),
        |command| {
            // Recheck the pathname binding before exec, as real launches do.
            // On macOS we exec through the privacy trampoline; the probe never
            // supplies a launch secret or registration channel on any platform.
            if !binding.current() || roster.catalog_probes_cancelled() {
                return Err(io::Error::other(
                    "manifest program changed or the daemon is shutting down",
                ));
            }
            #[cfg(target_os = "macos")]
            let child = subc_os::child_spawn::tokio_spawn_keeping(command, &[5])?;
            #[cfg(not(target_os = "macos"))]
            let child = subc_os::child_spawn::tokio_spawn(command)?;
            #[cfg(any(target_os = "linux", windows))]
            leader.set(child.id());
            Ok(child)
        },
        async |child| {
            let _gate = gate;
            #[cfg(target_os = "macos")]
            {
                let pid = child
                    .id()
                    .ok_or_else(|| io::Error::other("probe leader is not owned"))?;
                privacy
                    .confirm_manifest_child(pid, roster, || match approved {
                        Some(program) => program.check_files(true).map_err(io::Error::other),
                        None => Ok(()),
                    })
                    .await?;
            }
            #[cfg(target_os = "linux")]
            if let Some(program) = approved {
                let pid = child
                    .id()
                    .ok_or_else(|| io::Error::other("probe leader is not owned"))?;
                if super::spawn::observe_spawned_image(pid)
                    .and_then(|image| image.executable)
                    .is_some_and(|image| image != program.image)
                {
                    return Err(io::Error::other("spawned manifest program changed"));
                }
            }
            #[cfg(windows)]
            {
                // The spawn resolved a path again. Check the running image
                // against the files held since the program was identified and
                // approved, not against what that path names now.
                let image = capture.bind_tokio(child)?;
                if !image.runs_file(&binding._file)?
                    || approved
                        .map(|program| program.is_run_by(&image))
                        .transpose()?
                        == Some(false)
                {
                    return Err(io::Error::other("spawned manifest program changed"));
                }
                job.assign(child)?;
                has_container_barrier.set(true);
                subc_jobobject::resume_main_thread(image.process().pid())?;
            }
            Ok(())
        },
        Some(ManifestContainment {
            roster,
            has_container_barrier: &has_container_barrier,
            kill_tree: &|child| {
                #[cfg(unix)]
                super::containment::GroupTarget::OwnLeader.signal_rejected(child);
                #[cfg(windows)]
                let _ = job.terminate();
                #[cfg(not(unix))]
                let _ = child;
            },
        }),
    ));
    #[cfg(target_os = "linux")]
    if let Some(cgroup) = cgroup {
        cgroup.kill();
        if !executor.block_on(wait_for_empty(|| cgroup.empty())) {
            if let Some(pid) = leader.get() {
                roster.retain_catalog_probe_container(&spec.module_id, pid, move || cgroup.empty());
            }
            return Ok(None);
        }
    }
    #[cfg(windows)]
    if let Some(pid) = leader.get() {
        if !executor.block_on(wait_for_empty(|| matches!(job.process_count(), Ok(0)))) {
            roster.retain_catalog_probe_container(&spec.module_id, pid, move || {
                matches!(job.process_count(), Ok(0))
            });
            return Ok(None);
        }
    }
    Ok(result.ok())
}

#[cfg(any(target_os = "linux", windows))]
async fn wait_for_empty(empty: impl Fn() -> bool) -> bool {
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut interval = Duration::from_millis(1);
    loop {
        if empty() {
            return true;
        }
        let now = Instant::now();
        if now >= deadline {
            return false;
        }
        tokio::time::sleep_until((now + interval).min(deadline)).await;
        interval = (interval * 2).min(Duration::from_millis(100));
    }
}

fn program_identity(binding: &SpawnProgramBinding, env_digest: &[u8; 32]) -> io::Result<String> {
    // Read through the retained descriptor, not the configured name. Hash content as
    // well as file identity so an in-place replacement does not reuse a probe.
    let mut file = binding._file.try_clone()?;
    let mut hasher = Sha256::new();
    hasher.update(binding.path.as_os_str().as_encoded_bytes());
    hasher.update(format!("\0{:?}\0", binding.identity));
    hasher.update(env_digest);
    use std::io::{Read, Seek};
    file.rewind()?;
    if io::copy(&mut file.take(MAX_PROGRAM_BYTES + 1), &mut hasher)? > MAX_PROGRAM_BYTES {
        return Err(io::Error::other(
            "manifest program exceeds the identity size bound",
        ));
    }
    Ok(format!("sha256:{:x}", hasher.finalize()))
}

fn probe_environment<K, V>(
    configured: &[(String, String)],
    ambient: impl IntoIterator<Item = (K, V)>,
) -> BTreeMap<&'static str, OsString>
where
    K: AsRef<OsStr>,
    V: AsRef<OsStr>,
{
    // Probe processes have a deliberately narrower environment than regular
    // launches. Neither ambient secrets nor configured loader variables pass.
    let mut env = BTreeMap::new();
    let permitted = |key: &OsStr| {
        PROBE_ENV.iter().copied().find(|&allowed| {
            key == OsStr::new(allowed)
                || (cfg!(windows)
                    && key
                        .to_str()
                        .is_some_and(|key| key.eq_ignore_ascii_case(allowed)))
        })
    };
    for (key, value) in ambient {
        if let Some(key) = permitted(key.as_ref()) {
            env.insert(key, value.as_ref().to_owned());
        }
    }
    for (key, value) in configured {
        if let Some(key) = permitted(key.as_ref()) {
            env.insert(key, OsString::from(value));
        }
    }
    env
}

fn environment_digest(env: &BTreeMap<&str, OsString>) -> [u8; 32] {
    let mut hash = Sha256::new();
    for (key, value) in env {
        let value = value.as_encoded_bytes();
        hash.update((key.len() as u64).to_le_bytes());
        hash.update(key.as_bytes());
        hash.update((value.len() as u64).to_le_bytes());
        hash.update(value);
    }
    hash.finalize().into()
}

pub(super) fn environment_changed(
    previous: &[(String, String)],
    next: &[(String, String)],
) -> bool {
    previous != next
        && probe_environment(previous, std::env::vars_os())
            != probe_environment(next, std::env::vars_os())
}

#[cfg(all(test, windows))]
#[path = "catalog_probe_windows_tests.rs"]
mod windows_tests;

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use tokio::process::Command;

    include!("catalog_probe_lifecycle_tests.rs");

    #[test]
    fn catalog_probe_continues_slow_retries_after_the_burst() {
        let mut attempt = ProbeAttempt::default();
        let mut now = Instant::now();
        for millis in [
            25, 50, 100, 200, 400, 800, 1_600, 1_600, 1_600, 1_600, 30_000, 30_000,
        ] {
            attempt.defer(now);
            now += Duration::from_millis(millis);
            assert_eq!(attempt.retry_at(), Some(now));
            assert!(!attempt.complete);
        }
    }

    #[test]
    fn catalog_probe_digest_tracks_only_effective_allowlisted_environment() {
        let env = |home: &str, secret: &str| {
            environment_digest(&probe_environment(
                &[("PATH".into(), "/usr/bin".into())],
                [
                    ("PATH", "ignored-ambient"),
                    ("XDG_CONFIG_HOME", home),
                    ("TOKEN", secret),
                ],
            ))
        };
        assert_ne!(env("/config/a", "a"), env("/config/b", "a"));
        assert_eq!(env("/config/a", "a"), env("/config/a", "b"));
    }

    #[tokio::test]
    async fn catalog_probe_child_sees_only_allowlisted_daemon_environment() {
        let directory = cortexkit_test_support::ScratchDir::new("catalog-probe-environment");
        let xdg = directory.path().to_string_lossy().into_owned();
        let mut command = Command::new("/bin/sh");
        command.env("CATALOG_TEST_DAEMON_SECRET", "present before cleanup");
        let env = probe_environment(
            &[
                ("PATH".into(), "/usr/bin:/bin".into()),
                ("LD_PRELOAD".into(), "must-not-pass".into()),
            ],
            [
                ("PATH", "ambient-path"),
                ("XDG_DATA_HOME", &xdg),
                ("XDG_CONFIG_HOME", &xdg),
                ("XDG_RUNTIME_DIR", &xdg),
                ("CATALOG_TEST_DAEMON_SECRET", "present in daemon"),
                ("SUBC_LAUNCH_NONCE", "daemon-nonce"),
                ("SUBC_REGISTRATION_FD", "3"),
            ],
        );
        command.env_clear().envs(env);
        let output = subc_os::child_spawn::tokio_output(command.args([
            "-c", "printf '%s\\n' \"$PATH\" \"$XDG_DATA_HOME\" \"$XDG_CONFIG_HOME\" \"$XDG_RUNTIME_DIR\" \"${CATALOG_TEST_DAEMON_SECRET-unset}\" \"${LD_PRELOAD-unset}\" \"${SUBC_LAUNCH_NONCE-unset}\" \"${SUBC_REGISTRATION_FD-unset}\"",
        ])).await.unwrap();
        assert!(output.status.success());
        let expected = format!("/usr/bin:/bin\n{xdg}\n{xdg}\n{xdg}\nunset\nunset\nunset\nunset\n");
        assert_eq!(output.stdout, expected.as_bytes());
    }
}
