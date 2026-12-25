//! Keep a module's process running when Settings protection goes on.
//!
//! A process that was started without protection keeps running only if a start
//! under the new approval would give exactly the same process. Then it gets
//! what such a start would have given it: the binding to the approved program,
//! the record of the settings delivered to it and its rights at the service,
//! and nothing that such a start wouldn't have. After that nothing tells the two apart. In every other case
//! the caller stops the process and starts the module again.
//!
//! `config_gate/take_over.rs` holds what the approval itself found out about
//! the processes, under the lock that published it.

use super::*;
use crate::config_gate::{
    program::ProgramLaunch,
    runtime::{take_over::RunningProcess, RuntimeOwner, SpawnAdmission},
    GateError,
};
use crate::program_origin::LaunchWitness;
use crate::proxy_setting::ProxySetting;

/// How long a busy settings owner may hold up the decision. The locks are held
/// only briefly; a restart instead would end what the module is doing.
const BUDGET: Duration = Duration::from_secs(10);

/// Everything that a process was started with, as one digest: program,
/// arguments, the whole environment with the inherited part and the proxy from
/// the service's settings, working folder, protocol and container. The registration channel, the role of a replacement
/// and the launch nonce are left out, because they belong to one start.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct StartDigest(pub(super) [u8; 32]);

impl fmt::Debug for StartDigest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("StartDigest([redacted])")
    }
}

impl StartDigest {
    /// `program` is the file that was found for `spec`. `None` for a start that
    /// can't be written down exactly.
    pub(super) fn of(
        spec: &ModuleSpec,
        witness: &LaunchWitness,
        program: &std::path::Path,
        connection_file: Option<&std::path::Path>,
        proxy: Option<&ProxySetting>,
    ) -> Option<Self> {
        let start = (
            std::path::absolute(program).ok()?,
            &witness.args,
            witness.environment_digest.as_str(),
            &witness.working_directory,
            connection_file,
            spec.protocol == ModuleProtocol::Subc,
            spec.script.is_some(),
            spec.carry_containment,
            // It's put into the environment after the witness is taken.
            proxy.map(|proxy| (proxy.address(), proxy.no_proxy())),
        );
        // Paths that aren't text have no JSON form.
        let bytes = serde_json::to_vec(&start).ok()?;
        Some(Self(Sha256::digest(bytes).into()))
    }

    /// What a start of `launch` would have now.
    fn of_a_start_now(
        launch: &ProgramLaunch,
        connection_file: Option<&std::path::Path>,
        proxy: Option<&ProxySetting>,
    ) -> Option<Self> {
        let witness = LaunchWitness::capture(&launch.spec).ok()?;
        Self::of(
            &launch.spec,
            &witness,
            &launch.spec.program,
            connection_file,
            proxy,
        )
    }
}

enum NotTaken {
    /// Nothing is known yet. Ask again shortly.
    Busy(&'static str),
    Restart(&'static str),
}
use NotTaken::{Busy, Restart};

impl NotTaken {
    fn from_gate(error: &GateError, otherwise: &'static str) -> Self {
        if error.code == "config_delivery_deferred" {
            Busy("the settings owner stays busy")
        } else {
            Restart(otherwise)
        }
    }
}

/// Whether the running process of `child` has to be taken over or replaced:
/// it was started without an approval, or its approval ended when Settings
/// protection was turned off.
pub(super) fn is_due(
    spec: &ModuleSpec,
    runtime: &SupervisorRuntimeConfig,
    child: &SupervisedChild,
) -> bool {
    let (Some(spawn), Some(delivery)) = (&child.registration_spawn, &runtime.config_delivery)
    else {
        return false;
    };
    delivery.0.module_is_gated(&spec.module_id)
        && (child.admission_base.is_none()
            || delivery.0.stamp_channel_cutover_pending()
                && runtime
                    .supervisor_handle
                    .as_ref()
                    .is_some_and(|handle| handle.channel_binding_withdrawn(spawn)))
}

/// Take over the running process of `child` under the approval that has just
/// been given. `spec` is the approved entry. The error says why the process
/// has to be replaced instead.
pub(super) async fn take_over(
    spec: &ModuleSpec,
    runtime: &SupervisorRuntimeConfig,
    registry: &Registry,
    snapshot: &SharedSnapshot,
    child: &mut SupervisedChild,
) -> Result<(), &'static str> {
    let deadline = Instant::now() + BUDGET;
    loop {
        match attempt(spec, runtime, registry, snapshot, child, deadline).await {
            Ok(()) => return Ok(()),
            Err(Busy(_)) if Instant::now() < deadline => {
                tokio::time::sleep(config_delivery::CONFIG_ADMISSION_RETRY_DELAY).await;
            }
            Err(Busy(reason) | Restart(reason)) => return Err(reason),
        }
    }
}

async fn attempt(
    spec: &ModuleSpec,
    runtime: &SupervisorRuntimeConfig,
    registry: &Registry,
    snapshot: &SharedSnapshot,
    child: &mut SupervisedChild,
    deadline: Instant,
) -> Result<(), NotTaken> {
    let (Some(delivery), Some(handle)) = (&runtime.config_delivery, &runtime.supervisor_handle)
    else {
        return Err(Restart("the service has no approved settings"));
    };
    let owner = delivery.0.clone();
    let spawn = child
        .registration_spawn
        .clone()
        .ok_or(Restart("the process has no registration channel"))?;
    let connection = registered_connection(spec, registry, handle, &spawn)
        .ok_or(Restart("the module hasn't registered over its channel"))?;
    if spawn.has_nonce_consumer() {
        return Err(Restart("the module uses its launch nonce"));
    }
    let started = child.start_digest;
    #[cfg(test)]
    let started = started.filter(|_| !spawn.start_forgotten_for_test());
    let started = started.ok_or(Restart(
        "the service doesn't know how the process was started",
    ))?;
    if child.child.container().is_some() != spec.carry_containment {
        return Err(Restart("the process runs in another kind of container"));
    }
    let runs = matches!(child.try_wait(), Ok(None))
        && lock_snapshot(snapshot).is_ok_and(|state| {
            state.enabled && state.state == ModuleState::Running && !state.respawn_pending
        });
    if !runs {
        return Err(Restart("the process isn't running normally"));
    }
    let before = child
        .live_program_binding
        .clone()
        .zip(child._program_binding.clone())
        .zip(child.admission_base.clone());
    let process = RunningProcess {
        module: spec.module_id.clone(),
        connection,
        authority: spawn.authority.clone(),
        checked_before: before.is_some(),
        handed_over: spawn.handed_over_settings(),
    };

    let (admission, launch, base) = {
        let (spec, process) = (spec.clone(), process.clone());
        let connection_file = runtime.connection_file_path.clone();
        blocking(&owner, move |owner| {
            admit(owner, &spec, &process, started, connection_file.as_deref())
        })
        .await?
    };
    let launch_spec = launch.spec.clone();
    let (live, earlier) = match before {
        Some(((live, publication), admitted)) if admitted == base => {
            // Without protection, other files of the program could be exchanged
            // for a while, and the process may have read them then.
            if launch.inputs.len() != 1 {
                return Err(Restart("its program has several files"));
            }
            if live.expected_image().ok() != Some(launch.image) {
                return Err(Restart("its program file has been replaced"));
            }
            (live, Some(publication))
        }
        Some(_) => return Err(Restart("another program is approved now")),
        None => {
            let live = content_binding::LiveProgramBinding::new(
                launch,
                child,
                owner.clone(),
                base.clone(),
            )
            .ok_or(Restart("the running program can't be looked at"))?;
            (live, None)
        }
    };
    let running = child.process_identity;
    let checked = live.clone();
    blocking(&owner, move |_| check_running(&checked, running)).await?;

    let gate = owner
        .module_gate(&spec.module_id)
        .map_err(|error| NotTaken::from_gate(&error, "the settings aren't available"))?;
    let _gate = tokio::time::timeout_at(deadline, gate.lock_owned())
        .await
        .map_err(|_| Busy("the module's settings stay busy"))?;
    let (register, health) = (runtime.register_timeout, runtime.health.deadline);
    let declaration = admission.registration_declaration(&spec.module_id);
    let config_delivery = blocking(&owner, move |owner| {
        owner
            .take_over(&process, &admission, register, health)
            .map_err(|error| NotTaken::from_gate(&error, "the approval is over"))?
            .ok_or(Restart("the approval is about another process"))
    })
    .await?;

    // No await from here on: the binding and the records change together.
    let publication = match earlier {
        Some(publication) => publication
            .reinstate()
            .then_some(publication)
            .ok_or(Restart("the process has ended"))?,
        None => {
            let publication = handle
                .publish_adopted_program_binding(&spec.module_id, spawn.binding_key.clone())
                .ok_or(Restart("the program can't be bound"))?;
            publication.attach_checked(&live);
            if !spawn.take_binding(publication.clone()) {
                return Err(Restart("the process has ended"));
            }
            #[cfg(windows)]
            publication.hello_accepted();
            publication
        }
    };
    spawn.withdraw_consumer_nonce();
    child.admission_base = Some(base);
    child.live_program_binding = Some(live);
    child._program_binding = Some(publication);
    #[cfg(unix)]
    if let Some(container) = child.child.container() {
        containment::retire_binding_with(&container, child);
    }
    child.registration_declaration = declaration.clone();
    child.config_delivery = Some(config_delivery);
    child.registered_config_connection = Some(connection);
    child.launch_spec_digest = LaunchSpecDigest::from_spec(&launch_spec);
    let digest = child.launch_spec_digest.clone();
    update_snapshot(snapshot, Some(&spec.module_id), |state| {
        state.admission_refused = None;
        state.legacy_registration_spawn = false;
        state.registration_declaration = declaration;
        state.configuration_updated_since_spawn = false;
        state.launch_spec_digest = Some(digest);
    })
    .map_err(|_| Restart("the module's state can't be written"))
}

/// The connection over which the process of `spawn` registered itself, if it
/// did so over the channel that it inherited from this service.
fn registered_connection(
    spec: &ModuleSpec,
    registry: &Registry,
    handle: &SupervisorHandle,
    spawn: &Arc<RegistrationSpawn>,
) -> Option<ConnectionId> {
    let connection = registry
        .get_module(&spec.module_id)
        .ok()
        .flatten()?
        .connection_id;
    let own = handle
        .registration_spawn(connection)
        .is_some_and(|current| Arc::ptr_eq(&current, spawn));
    (own && spawn.registered() && spawn.launch_ready()).then_some(connection)
}

/// Prepare a start as if the module had to be started now, and compare it with
/// the start of the running process.
fn admit(
    owner: &RuntimeOwner,
    spec: &ModuleSpec,
    process: &RunningProcess,
    started: StartDigest,
    connection_file: Option<&std::path::Path>,
) -> Result<(SpawnAdmission, ProgramLaunch, subc_config::Digest), NotTaken> {
    let known = |known: Result<bool, GateError>, otherwise| match known {
        Ok(true) => Ok(()),
        Ok(false) => Err(Restart(otherwise)),
        Err(error) => Err(NotTaken::from_gate(&error, otherwise)),
    };
    known(
        owner.judged_running(process),
        "the approval found no proof of its program, or settings that need a start",
    )?;
    let mut admission = owner
        .prepare_spawn(spec)
        .map_err(|error| NotTaken::from_gate(&error, "the approved program can't be started"))?;
    let (Some(base), Some(launch)) = (admission.approved_base().cloned(), admission.launch.take())
    else {
        return Err(Restart("the approval doesn't cover the module"));
    };
    let now = StartDigest::of_a_start_now(&launch, connection_file, admission.proxy.as_ref());
    if now != Some(started) {
        return Err(Restart("a start would look different now"));
    }
    known(
        owner.runs_approved_file(process, &launch),
        "its program file has been replaced",
    )?;
    Ok((admission, launch, base))
}

/// Look at the running program itself, as at the start under an approval.
fn check_running(
    live: &content_binding::LiveProgramBinding,
    running: Option<ProcessIdentity>,
) -> Result<(), NotTaken> {
    let Err(error) = live.verdict() else {
        return Ok(());
    };
    // Linux shows nobody the program of a process that hides its memory, such
    // as the credential vault. The proof from its launch counts then: this
    // very process was seen running the approved file before it hid.
    #[cfg(target_os = "linux")]
    if error.code == "config_delivery_deferred"
        && running
            .is_some_and(|running| program_binding::hides_image(running.pid, running.start_time))
    {
        return Ok(());
    }
    #[cfg(not(target_os = "linux"))]
    let _ = running;
    Err(NotTaken::from_gate(
        &error,
        "it doesn't run the approved program",
    ))
}

async fn blocking<T: Send + 'static>(
    owner: &Arc<RuntimeOwner>,
    work: impl FnOnce(&RuntimeOwner) -> Result<T, NotTaken> + Send + 'static,
) -> Result<T, NotTaken> {
    owner
        .on_blocking(move |owner| Ok(work(&owner)))
        .await
        .map_err(|error| NotTaken::from_gate(&error, "the settings aren't available"))?
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    /// The parts of a start that a test with real modules can't change one by
    /// one: they belong to the whole service.
    #[test]
    fn a_start_digest_tells_every_part_of_a_start_apart() {
        let spec = ModuleSpec {
            script: None,
            module_id: "example".into(),
            program: "example".into(),
            args: vec!["one".into()],
            env: vec![("EXAMPLE".into(), "1".into())],
            reserved: false,
            reserved_prefixes: vec![],
            protocol: ModuleProtocol::Subc,
            overlap: Default::default(),
            carry_containment: false,
        };
        let root = std::env::current_dir().unwrap();
        let (program, file) = (root.join("example"), root.join("connection.json"));
        let witness = LaunchWitness::capture(&spec).unwrap();
        let of = |spec: &ModuleSpec, witness: &LaunchWitness, program: &Path, file: &Path| {
            StartDigest::of(spec, witness, program, Some(file), None).unwrap()
        };
        let digest = of(&spec, &witness, &program, &file);
        assert_eq!(digest, of(&spec, &witness, &program, &file));

        let mut others = vec![
            of(&spec, &witness, &root.join("other"), &file),
            of(&spec, &witness, &program, &root.join("other")),
        ];
        let mut elsewhere = witness.clone();
        elsewhere.working_directory = root.join("folder");
        others.push(of(&spec, &elsewhere, &program, &file));
        let changes: [fn(&mut ModuleSpec); 4] = [
            |spec| spec.args.push("two".into()),
            |spec| spec.env[0].1 = "2".into(),
            |spec| spec.protocol = ModuleProtocol::None,
            |spec| spec.carry_containment = true,
        ];
        for change in changes {
            let mut spec = spec.clone();
            change(&mut spec);
            let witness = LaunchWitness::capture(&spec).unwrap();
            others.push(of(&spec, &witness, &program, &file));
        }
        let with_proxy = |address: &str, direct: &[&str]| {
            let settings = serde_json::json!({"proxy": {"address": address, "direct": direct}});
            let proxy = ProxySetting::in_settings(&settings).unwrap();
            StartDigest::of(&spec, &witness, &program, Some(&file), Some(&proxy)).unwrap()
        };
        let proxy = with_proxy("http://proxy.example:8080", &[]);
        assert_eq!(proxy, with_proxy("http://proxy.example:8080", &[]));
        assert_ne!(
            proxy,
            with_proxy("http://proxy.example:8080", &["intranet.example"])
        );
        assert_ne!(proxy, with_proxy("http://other.example:8080", &[]));
        others.push(proxy);
        for other in others {
            assert_ne!(other, digest);
        }
        // The module's rights at the service aren't part of its process.
        let mut spec = spec;
        spec.reserved = true;
        assert_eq!(of(&spec, &witness, &program, &file), digest);
    }
}
