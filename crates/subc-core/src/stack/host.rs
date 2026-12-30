#[cfg(target_os = "linux")]
use std::fs;
use std::{collections::BTreeMap, path::Path, time::Duration};

use subc_client_rs::{ConsumerOptions, SubcConsumer, SupervisorListResponse};
use subc_control::{SupervisorHealthReport, SupervisorHealthReports};
use subc_daemon::{LiveChild, LiveChildrenRoster, RecordReadError};

use super::{Stack, SurvivorReason};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ProcessReading {
    Gone,
    Alive(u64),
    Unreadable,
}

pub(super) trait Host {
    fn list(&mut self, limit: Duration) -> Option<SupervisorListResponse>;
    fn cached_health(&mut self, limit: Duration) -> Vec<SupervisorHealthReport>;
    fn connects(&mut self, limit: Duration) -> bool;
    fn roster(&mut self) -> Result<Option<LiveChildrenRoster>, RecordReadError>;
    fn configured(&mut self) -> Result<BTreeMap<String, bool>, String>;
    fn process(&mut self, pid: u32) -> ProcessReading;
    fn daemon_process(&mut self, pid: u32) -> ProcessReading;
    fn daemon_epoch(&mut self, pid: u32) -> Option<u64>;
    fn bind_daemon(&mut self, pid: u32, reported_epoch: u64) -> ProcessReading {
        let reading = self.daemon_process(pid);
        let ProcessReading::Alive(native) = reading else {
            return reading;
        };
        let epoch = self.daemon_epoch(pid);
        match self.daemon_process(pid) {
            ProcessReading::Gone => ProcessReading::Gone,
            ProcessReading::Alive(after) if after == native && epoch == Some(reported_epoch) => {
                reading
            }
            _ => ProcessReading::Unreadable,
        }
    }
    fn executable(&mut self, child: &LiveChild) -> Option<SurvivorReason>;
    fn same_boot(&mut self, child: &LiveChild) -> Option<bool>;
    fn container_empty(&mut self, child: &LiveChild) -> bool;
    /// Whether everything that a module started ends with the service. On Windows
    /// only the service holds the job that a module and its programs run in, and
    /// Windows ends them all when that last handle closes. The record can't say
    /// that a job is empty, as it can for a cgroup or a process group.
    fn programs_end_with_the_service(&self) -> bool {
        cfg!(windows)
    }
}

pub(super) struct SystemHost<'a> {
    pub stack: &'a Stack,
    pub runtime: tokio::runtime::Runtime,
}

impl SystemHost<'_> {
    async fn connect(connection: Option<&Path>) -> Option<SubcConsumer> {
        let found = subc_transport::connection_file::discover(connection).ok()?;
        SubcConsumer::connect(&found.path, ConsumerOptions::default())
            .await
            .ok()
    }
}

impl Host for SystemHost<'_> {
    fn list(&mut self, limit: Duration) -> Option<SupervisorListResponse> {
        self.runtime.block_on(async {
            tokio::time::timeout(limit, async {
                Self::connect(self.stack.connection.as_deref())
                    .await?
                    .supervisor_list()
                    .await
                    .ok()
            })
            .await
            .ok()
            .flatten()
        })
    }

    fn cached_health(&mut self, limit: Duration) -> Vec<SupervisorHealthReport> {
        self.runtime.block_on(async {
            tokio::time::timeout(limit, async {
                Self::connect(self.stack.connection.as_deref())
                    .await?
                    .supervisor_health_reports()
                    .await
                    .ok()
            })
            .await
            .ok()
            .flatten()
            .map_or_else(Vec::new, SupervisorHealthReports::into_modules)
        })
    }

    fn connects(&mut self, limit: Duration) -> bool {
        self.runtime.block_on(async {
            tokio::time::timeout(limit, Self::connect(self.stack.connection.as_deref()))
                .await
                .is_ok_and(|connected| connected.is_some())
        })
    }

    fn roster(&mut self) -> Result<Option<LiveChildrenRoster>, RecordReadError> {
        let run = subc_daemon::daemon_config::daemon_run_dir()
            .map_err(|error| RecordReadError::Io(std::io::Error::other(error)))?;
        subc_daemon::read_live_children_roster(&run.join("live-children.json"))
    }

    fn configured(&mut self) -> Result<BTreeMap<String, bool>, String> {
        Ok(subc_daemon::daemon_config::load(&self.stack.config)
            .map_err(|error| error.to_string())?
            .into_iter()
            .flat_map(|config| config.modules)
            .map(|module| (module.module_id, module.health.http.is_some()))
            .collect())
    }

    fn process(&mut self, pid: u32) -> ProcessReading {
        process(pid)
    }

    fn daemon_process(&mut self, pid: u32) -> ProcessReading {
        process(pid)
    }

    fn daemon_epoch(&mut self, pid: u32) -> Option<u64> {
        subc_os::process_start_time_ms(pid)
    }

    fn executable(&mut self, child: &LiveChild) -> Option<SurvivorReason> {
        executable(child)
    }

    fn same_boot(&mut self, child: &LiveChild) -> Option<bool> {
        same_boot(child)
    }

    fn container_empty(&mut self, child: &LiveChild) -> bool {
        container_empty(child)
    }
}

pub(super) fn roster_liveness(host: &mut impl Host, child: &LiveChild) -> ProcessReading {
    let boot = host.same_boot(child);
    if boot == Some(false) {
        return ProcessReading::Gone;
    }
    match (host.process(child.pid), child.start_time) {
        (ProcessReading::Alive(now), Some(recorded)) if now != recorded => ProcessReading::Gone,
        (ProcessReading::Alive(_), None) => ProcessReading::Unreadable,
        (ProcessReading::Alive(_), _) if boot.is_none() => ProcessReading::Unreadable,
        (reading, _) => reading,
    }
}

pub(crate) fn process(pid: u32) -> ProcessReading {
    if pid == 0 {
        return ProcessReading::Unreadable;
    }
    #[cfg(unix)]
    if pid > 1 {
        // The kernel inspection distinguishes absence from a failed read on
        // Darwin, where Process::open alone collapses those two cases.
        return match subc_os::process_group::inspect(pid) {
            Ok(Some(identity)) if !identity.exited => ProcessReading::Alive(identity.start_time),
            #[cfg(target_os = "linux")]
            Ok(None)
                if subc_os::Process::open(pid)
                    .ok()
                    .flatten()
                    .is_some_and(|process| process.is_alive_but_unobservable()) =>
            {
                ProcessReading::Unreadable
            }
            Ok(_) => ProcessReading::Gone,
            Err(_) => ProcessReading::Unreadable,
        };
    }
    match subc_os::Process::open(pid) {
        Ok(None) if cfg!(windows) => ProcessReading::Gone,
        Ok(Some(process)) => {
            if let Some(value) = process.observe() {
                return ProcessReading::Alive(value.start_time);
            }
            // Windows can still open an exited process while another handle
            // keeps the process object alive. Distinguish exit from a failed read.
            #[cfg(windows)]
            if matches!(process.wait_for_exit(Duration::ZERO), Ok(true)) {
                return ProcessReading::Gone;
            }
            ProcessReading::Unreadable
        }
        // Whoever compares this start time with a recorded one then sees that a
        // process that nobody may open is another one.
        #[cfg(windows)]
        Err(_) => match subc_os::listed_start_time(pid) {
            Ok(Some(start_time)) => ProcessReading::Alive(start_time),
            Ok(None) => ProcessReading::Gone,
            Err(_) => ProcessReading::Unreadable,
        },
        _ => ProcessReading::Unreadable,
    }
}

fn executable(child: &LiveChild) -> Option<SurvivorReason> {
    use SurvivorReason::{ExecutableChanged, IdentityUnreadable};
    let Some(recorded) = child.executable else {
        return Some(IdentityUnreadable);
    };
    let Some(image) = subc_os::Process::open(child.pid)
        .ok()
        .flatten()
        .and_then(|process| process.observe())
        .filter(|observed| Some(observed.start_time) == child.start_time)
        .and_then(|observed| observed.executable)
    else {
        // Windows has no read of the image's file ID from a live process.
        return Some(IdentityUnreadable);
    };
    if (recorded.device, recorded.inode) != (image.device, image.inode) {
        return Some(ExecutableChanged);
    }
    #[cfg(target_os = "linux")]
    {
        // procfs can still stat the old inode after replacement. Even then,
        // an executable removed from its path doesn't prove the PID exited.
        let Ok(path) = fs::read_link(format!("/proc/{}/exe", child.pid)) else {
            return Some(IdentityUnreadable);
        };
        if path.as_os_str().as_encoded_bytes().ends_with(b" (deleted)") {
            return Some(ExecutableChanged);
        }
        match subc_os::file_identity(&path) {
            None => return Some(IdentityUnreadable),
            Some(current) if current != image => return Some(ExecutableChanged),
            _ => {}
        }
    }
    None
}

fn same_boot(child: &LiveChild) -> Option<bool> {
    if cfg!(unix) {
        if let Some(boot) = child
            .container
            .as_ref()
            .and_then(|container| container.boot_id.as_deref())
        {
            return subc_os::boot_id::is_current(boot).ok();
        }
    }
    Some(true)
}

fn container_empty(child: &LiveChild) -> bool {
    if same_boot(child) == Some(false) {
        return true;
    }
    let Some(container) = &child.container else {
        return false;
    };
    if !container
        .boot_id
        .as_deref()
        .is_some_and(|boot| matches!(subc_os::boot_id::is_current(boot), Ok(true)))
    {
        return false;
    }
    #[cfg(target_os = "linux")]
    if let Some(path) = &container.cgroup_path {
        // systemd removes the service's whole cgroup when the service has
        // ended, and the kernel refuses that while a process is inside: a
        // missing folder proves an empty one. A folder that still exists is
        // empty only when the kernel's own counter says so.
        return match subc_cgroup::recorded_path_is_gone(path) {
            Ok(true) => true,
            Ok(false) => fs::read_to_string(path.join("cgroup.events"))
                .is_ok_and(|text| text.lines().any(|line| line == "populated 0")),
            Err(_) => false,
        };
    }
    #[cfg(unix)]
    if let (Some(group), Some(session), Some(_)) = (
        container.pgid,
        container.session_id,
        container.created_start_time,
    ) {
        // On macOS libproc can list just the group's PIDs. Inspecting every
        // process would make unrelated, protected system PIDs block a stop.
        #[cfg(target_os = "macos")]
        let candidates = subc_os::process_group::members(group);
        #[cfg(not(target_os = "macos"))]
        let candidates = subc_os::process_group::pids();
        return group > 1
            && candidates.is_ok_and(|pids| {
                pids.into_iter()
                    .all(|pid| match subc_os::process_group::inspect(pid) {
                        Ok(None) => true,
                        Ok(Some(identity)) => {
                            identity.exited
                                || identity.pgid != group
                                || identity.session_id != session
                        }
                        Err(_) => false,
                    })
            });
    }
    false
}

/// A stopped leader does not identify a stopped tree. Use the same boot,
/// process and container observations as stack stop, without sending a signal.
pub(super) fn record_proves_module_ended(roster: &LiveChildrenRoster, module: &str) -> bool {
    let rows = || {
        roster
            .children
            .iter()
            .filter(|child| child.module_id == module)
    };
    if rows().next().is_none() {
        return true;
    }
    if !rows().any(|child| child.container.is_some()) {
        return false;
    }
    rows().all(|child| {
        if same_boot(child) == Some(false) {
            return true;
        }
        let gone = match process(child.pid) {
            ProcessReading::Gone => true,
            ProcessReading::Alive(birth) => child.start_time.is_some_and(|then| then != birth),
            ProcessReading::Unreadable => false,
        };
        gone && match &child.container {
            Some(_) => container_empty(child),
            None => child.cgroup_name.as_ref().is_none_or(|name| {
                rows().any(|row| row.container.is_some() && row.cgroup_name.as_ref() == Some(name))
            }),
        }
    })
}

#[cfg(unix)]
#[test]
fn offline_undo_requires_an_empty_recorded_container_not_only_a_gone_leader() {
    use std::{os::unix::process::CommandExt, process::Command};
    let mut helper = Command::new("/bin/sleep")
        .arg("60")
        .process_group(0)
        .spawn()
        .unwrap();
    let identity = subc_os::process_group::inspect(helper.id())
        .unwrap()
        .unwrap();
    let mut roster = LiveChildrenRoster {
        version: 2,
        children: vec![LiveChild {
            module_id: "worker".into(),
            pid: identity.pid,
            protocol: subc_control::ModuleProtocol::Subc,
            // The recorded process creation time does not identify this process,
            // but the process is still in the recorded group and session.
            start_time: Some(identity.start_time.saturating_add(1)),
            executable: None,
            cgroup_name: None,
            container: Some(subc_daemon::ContainerIdentity {
                pgid: Some(identity.pgid),
                created_start_time: Some(identity.start_time.saturating_add(1)),
                boot_id: Some(subc_os::boot_id::current().unwrap()),
                session_id: Some(identity.session_id),
                cgroup_path: None,
            }),
        }],
        retained_reasons: Default::default(),
    };
    let proven_while_running = record_proves_module_ended(&roster, "worker");
    helper.kill().unwrap();
    helper.wait().unwrap();
    assert!(!proven_while_running);
    assert!(record_proves_module_ended(&roster, "worker"));
    roster.children[0].container = None;
    assert!(!record_proves_module_ended(&roster, "worker"));
}

#[cfg(all(test, target_os = "macos"))]
#[test]
fn stopped_module_group_is_empty_even_when_system_pids_cannot_be_inspected() {
    use std::{os::unix::process::CommandExt, process::Command};

    let mut process = Command::new("/bin/sleep")
        .arg("60")
        .process_group(0)
        .spawn()
        .unwrap();
    let identity = subc_os::process_group::inspect(process.id());
    let boot_id = subc_os::boot_id::current();
    let child = identity
        .ok()
        .flatten()
        .zip(boot_id.ok())
        .map(|(identity, boot_id)| LiveChild {
            module_id: "worker".into(),
            pid: identity.pid,
            protocol: subc_control::ModuleProtocol::Subc,
            start_time: Some(identity.start_time),
            executable: None,
            cgroup_name: None,
            container: Some(subc_daemon::ContainerIdentity {
                pgid: Some(identity.pgid),
                created_start_time: Some(identity.start_time),
                boot_id: Some(boot_id),
                session_id: Some(identity.session_id),
                cgroup_path: None,
            }),
        });
    let empty_while_running = child.as_ref().is_some_and(container_empty);
    let killed = process.kill();
    process.wait().unwrap();
    killed.unwrap();

    assert!(
        !empty_while_running,
        "the running module still owns its group"
    );
    assert!(container_empty(
        &child.expect("could not record the process group")
    ));
}

#[cfg(target_os = "linux")]
#[test]
fn a_removed_cgroup_is_an_empty_container_and_a_living_one_is_not() {
    let child = |path: &str| LiveChild {
        module_id: "worker".into(),
        pid: 0,
        protocol: subc_control::ModuleProtocol::Subc,
        start_time: Some(1),
        executable: None,
        cgroup_name: Some("m-worker".into()),
        container: Some(subc_daemon::ContainerIdentity {
            pgid: None,
            created_start_time: None,
            boot_id: Some(subc_os::boot_id::current().unwrap()),
            session_id: None,
            cgroup_path: Some(path.into()),
        }),
    };
    if !Path::new("/sys/fs/cgroup/cgroup.controllers").is_file() {
        eprintln!("SKIP: no cgroup v2 at /sys/fs/cgroup");
        return;
    }
    // The service has ended, and systemd took its cgroup away.
    assert!(container_empty(&child(
        "/sys/fs/cgroup/subc-no-such.service/subc-modules/m-worker"
    )));
    // A missing folder that isn't a cgroup proves nothing.
    assert!(!container_empty(&child("/tmp/subc-no-such.service")));
    // This test's own cgroup exists and holds this test.
    let own = fs::read_to_string("/proc/self/cgroup").unwrap();
    let own = own
        .lines()
        .find_map(|line| line.strip_prefix("0::/"))
        .unwrap();
    if !own.is_empty() {
        assert!(!container_empty(&child(&format!("/sys/fs/cgroup/{own}"))));
    }
}
