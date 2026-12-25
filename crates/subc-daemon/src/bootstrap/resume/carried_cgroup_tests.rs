//! A handover and a live-children record in the exact form that 0.25.36 and
//! 0.25.37 write for modules in cgroups, taken over by this image. The two
//! files were written by hand from that version's code. Each test fills in
//! the processes and folders it made. They hold three modules:
//!
//! - `harness` keeps its cgroup across restarts and never restarted, so the
//!   container's row and its own row have the same pid;
//! - `restarted` keeps its cgroup too, and the container's row still names the
//!   first process, which is gone;
//! - `plain` runs in a cgroup that ends with it.

use super::*;
use crate::{
    live_children::{RecordedChild, SweepBounds},
    supervise::{
        fake_cgroups::{self, FakeCgroups},
        HealthConfig, ModuleSpec, RestartPolicy,
    },
    Registry,
};
use cortexkit_test_support::ScratchDir;
use hmac::{Hmac, Mac};
use std::{os::unix::process::CommandExt, sync::Arc};

const HANDOVER: &str =
    include_str!("../../../tests/fixtures/handover-0.25.36-carried-cgroups.json");
const RECORD: &str =
    include_str!("../../../tests/fixtures/live-children-0.25.36-carried-cgroups.json");
const KEY: &[u8; 32] = b"0123456789abcdef0123456789abcdef";
const ATTEMPT: [u8; 16] = [0xc3; 16];

struct Owned(std::process::Child);

impl Owned {
    fn sleep() -> Self {
        Self(
            std::process::Command::new("/bin/sleep")
                .arg("600")
                .process_group(0)
                .spawn()
                .unwrap(),
        )
    }
    fn pid(&self) -> u32 {
        self.0.id()
    }
    fn alive(&self) -> bool {
        matches!(subc_os::child_exit::observe(self.pid()), Ok(None))
    }
}

impl Drop for Owned {
    fn drop(&mut self) {
        // The daemon under test can have reaped it already.
        if subc_os::child_exit::observe(self.pid()).is_ok() {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

struct Module {
    process: Owned,
    /// A program that the module started in its cgroup.
    helper: Owned,
    cgroup: PathBuf,
}

struct Rig {
    scratch: ScratchDir,
    cgroups: FakeCgroups,
    modules: BTreeMap<&'static str, Module>,
    handover: Handover,
    record: Vec<RecordedChild>,
}

fn start_time(pid: u32) -> u64 {
    subc_os::start_time(pid).unwrap()
}

impl Rig {
    fn new(label: &str) -> Self {
        let cgroups = FakeCgroups::new(&format!("{label}-cgroups"));
        // The first process of the restarted module's container, long gone.
        let first = Owned::sleep();
        let (first_pid, first_start) = (first.pid(), start_time(first.pid()));
        let modules: BTreeMap<_, _> = [
            ("harness", "harness_208611740523998120447163958206114873305"),
            ("plain", "plain_91740086235517390462851937700412956683"),
            (
                "restarted",
                "restarted_17750293846610938472650183746529103847",
            ),
        ]
        .into_iter()
        .map(|(id, name)| {
            let (process, helper) = (Owned::sleep(), Owned::sleep());
            let cgroup = cgroups.populate(name, &[process.pid(), helper.pid()]);
            let module = Module {
                process,
                helper,
                cgroup,
            };
            (id, module)
        })
        .collect();
        drop(first);

        let image = subc_os::Process::open(modules["plain"].process.pid())
            .unwrap()
            .unwrap()
            .observe()
            .unwrap()
            .executable
            .unwrap();
        let mut facts = vec![
            ("98654", first_pid.to_string()),
            ("604755", first_start.to_string()),
            ("77244", {
                let session = subc_os::process_group::session_id(std::process::id());
                session.unwrap().unwrap().to_string()
            }),
            (
                "3f0e9a52-7c55-4a0a-9a0b-2d6a5f1c9e10",
                subc_os::boot_id::current().unwrap(),
            ),
            ("2049", image.device.to_string()),
            ("771001", image.inode.to_string()),
            (
                "\"device\":29,",
                format!(
                    "\"device\":{},",
                    modules["plain"].cgroup.metadata().unwrap().dev()
                ),
            ),
            (
                "/sys/fs/cgroup/user.slice/user-1001.slice/user@1001.service/app.slice/cortexkit-subc.service/daemon/subc-modules",
                modules["plain"].cgroup.parent().unwrap().display().to_string(),
            ),
        ];
        for (id, pid, start, inode) in [
            ("harness", "84925", "553459", "40811"),
            ("plain", "84931", "553461", "40833"),
            ("restarted", "102603", "611102", "40922"),
        ] {
            let module = &modules[id];
            facts.extend([
                (pid, module.process.pid().to_string()),
                (start, start_time(module.process.pid()).to_string()),
                (inode, module.cgroup.metadata().unwrap().ino().to_string()),
            ]);
        }
        let fill = |text: &str| {
            // Mark every place first, so that a value can't look like one.
            let marked =
                facts
                    .iter()
                    .enumerate()
                    .fold(text.to_owned(), |text, (index, (place, _))| {
                        assert!(HANDOVER.contains(place) || RECORD.contains(place));
                        text.replace(place, &format!("<{index}>"))
                    });
            facts
                .iter()
                .enumerate()
                .fold(marked, |text, (index, (_, value))| {
                    text.replace(&format!("<{index}>"), value)
                })
        };
        let json = fill(HANDOVER.trim_end());
        let mut mac = Hmac::<Sha256>::new_from_slice(KEY).unwrap();
        mac.update(json.as_bytes());
        let tag = HexBytes(<[u8; 32]>::from(mac.finalize().into_bytes()));
        let handover = handover::decode(format!("{json}\n{tag}\n").as_bytes(), KEY).unwrap();

        let scratch = ScratchDir::new(label);
        let path = scratch.join(live_children::LIVE_CHILDREN_FILE_NAME);
        fs::write(&path, fill(RECORD)).unwrap();
        let (record, reasons) = live_children::read_record_entries(&path).unwrap();
        assert!(reasons.is_empty());
        Self {
            scratch,
            cgroups,
            modules,
            handover,
            record,
        }
    }

    fn write_record(&self, rows: &[RecordedChild]) -> RunDirLock {
        let path = self.scratch.join(live_children::LIVE_CHILDREN_FILE_NAME);
        live_children::write_record_with_reasons(&path, rows, BTreeMap::new()).unwrap();
        RunDirLock::acquire(&path).unwrap()
    }

    /// Everything the service does with a handover between its start and the
    /// modules' return: read it, sweep, and take the modules over.
    async fn resume(
        &mut self,
        placement: Option<&subc_cgroup::Placement>,
        lost_before_install: Option<&str>,
        prepare: impl FnOnce(&Supervisor),
    ) -> Resumed {
        let owner = self.write_record(&self.record);
        let handover = self.handover.clone();
        let streams = handover
            .descriptor_numbers()
            .map(|fd| (fd, File::open("/dev/null").unwrap().into()))
            .collect();
        let plan = Resume {
            handover,
            measured_sha256: HexBytes([0; 32]),
            streams,
            deadline: Instant::now() + Duration::from_secs(60),
            #[cfg(feature = "test-support")]
            pause_install: None,
        }
        .reconcile(&owner, placement)
        .unwrap();
        live_children::sweep_orphans_with_placement(
            &owner,
            &plan.protected,
            SweepBounds::default(),
            placement,
        )
        .await;
        if let Some(lost) = lost_before_install {
            let (mut rows, _) =
                live_children::read_record_entries(owner.live_children_record()).unwrap();
            rows.retain(|row| row.child.module_id != lost);
            live_children::write_record_with_reasons(
                owner.live_children_record(),
                &rows,
                BTreeMap::new(),
            )
            .unwrap();
        }
        let handle = SupervisorHandle::new();
        plan.begin_report(&handle);
        let policy = RestartPolicy::new(3, Duration::from_millis(5));
        let supervisor = Supervisor::new_for_test(Arc::new(Registry::default()), policy)
            .with_handle(handle.clone())
            .with_owned_live_children_record(&owner, &plan.protected)
            .with_cgroup_placement(placement.cloned());
        prepare(&supervisor);
        let registered: RegisteredCohort = self
            .modules
            .keys()
            .map(|id| {
                let spec = ModuleSpec {
                    script: None,
                    carry_containment: *id != "plain",
                    module_id: (*id).into(),
                    program: "/bin/sleep".into(),
                    args: vec!["600".into()],
                    env: ["XDG_DATA_HOME", "XDG_RUNTIME_DIR", "XDG_CONFIG_HOME"]
                        .into_iter()
                        .map(|key| (key.into(), self.scratch.path().display().to_string()))
                        .collect(),
                    reserved: false,
                    reserved_prefixes: vec![],
                    protocol: subc_control::ModuleProtocol::None,
                    overlap: Default::default(),
                };
                let registered = supervisor
                    .register_configured_with_health(
                        spec,
                        true,
                        HealthConfig::default(),
                        Some(5_000),
                        policy,
                        Duration::from_secs(60),
                    )
                    .unwrap();
                ((*id).to_owned(), (registered, true))
            })
            .collect();
        let preparations = plan.stage_preparations(&handle, &registered);
        let planned = plan
            .install(&supervisor, registered, preparations)
            .await
            .expect("one module's takeover must not end the service");
        assert!(planned.is_empty());
        Resumed {
            handle,
            supervisor,
            owner,
        }
    }
}

struct Resumed {
    handle: SupervisorHandle,
    supervisor: Supervisor,
    owner: RunDirLock,
}

impl Resumed {
    fn report(&self, id: &str) -> String {
        let report = self.handle.resume_report().unwrap();
        let modules = report["modules"].as_array().unwrap();
        let module = modules.iter().find(|module| module["id"] == id).unwrap();
        module["disposition"].as_str().unwrap().to_owned()
    }

    /// Answer for the module's HELLO, which its program would send now.
    async fn accept(&self, id: &str) {
        self.handle
            .pending_adoptions
            .remove_pending(id, ATTEMPT)
            .unwrap_or_else(|| panic!("{id} was not taken over: {}", self.report(id)))
            .accepted
            .send(Ok(None))
            .unwrap();
        until(|| self.report(id) == "resumed").await;
    }

    fn pid(&self, id: &str) -> Option<u32> {
        self.handle.get(id).unwrap().status().unwrap().pid
    }

    fn rows(&self, id: &str) -> Vec<live_children::LiveChild> {
        let mut rows = live_children::read_record(self.owner.live_children_record()).unwrap();
        rows.retain(|row| row.module_id == id);
        rows
    }
}

async fn until(mut condition: impl FnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(20), async {
        while !condition() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the condition did not hold in time");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn carried_cgroups_of_a_handover_of_0_25_36_keep_running_through_a_restart() {
    let mut rig = Rig::new("carried-cgroups-0-25-36");
    let placement = rig.cgroups.placement.clone();
    let resumed = rig.resume(Some(&placement), None, |_| {}).await;
    for (id, module) in &rig.modules {
        resumed.accept(id).await;
        assert_eq!(resumed.pid(id), Some(module.process.pid()));
        assert!(module.process.alive() && module.helper.alive(), "{id}");
        assert!(module.cgroup.is_dir(), "{id}");
    }
    for id in ["harness", "restarted"] {
        let module = &rig.modules[id];
        let container = |rows: &[live_children::LiveChild]| {
            let mut containers = rows.iter().filter(|row| row.is_cgroup_container());
            let row = containers.next().unwrap().clone();
            assert!(containers.next().is_none());
            row
        };
        let before = resumed.rows(id);
        assert_eq!(before.len(), 2, "{before:?}");

        let supervised = resumed.handle.get(id).unwrap();
        supervised.restart(None).await.unwrap();
        until(|| {
            resumed
                .pid(id)
                .is_some_and(|pid| pid != module.process.pid())
        })
        .await;
        assert!(!module.process.alive());
        assert!(module.helper.alive(), "{id}: a restart keeps the helper");
        let after = resumed.rows(id);
        assert_eq!(container(&after), container(&before));
        let next = after.iter().find(|row| !row.is_cgroup_container()).unwrap();
        assert_eq!(Some(next.pid), resumed.pid(id));
        assert_eq!(
            next.cgroup_name,
            container(&before).cgroup_name,
            "the replacement joins the same cgroup"
        );

        supervised.stop().await.unwrap();
        until(|| !module.helper.alive()).await;
        assert!(!module.cgroup.exists());
        assert!(resumed.rows(id).is_empty());
    }
    assert!(rig.modules["plain"].process.alive());
    drop(resumed.supervisor);
}

/// Break one module's proof, and expect exactly that module to be ended with
/// everything in its cgroup and started again.
async fn only_the_unproven_module_restarts(
    id: &str,
    has_placement: bool,
    forge: impl FnOnce(&mut Rig),
) {
    let mut rig = Rig::new("carried-cgroup-unproven");
    forge(&mut rig);
    let placement = has_placement.then(|| rig.cgroups.placement.clone());
    let resumed = rig.resume(placement.as_ref(), None, |_| {}).await;
    let module = &rig.modules[id];
    until(|| resumed.report(id) == "restarted").await;
    assert!(!module.process.alive() && !module.helper.alive());
    assert!(resumed
        .pid(id)
        .is_some_and(|pid| pid != module.process.pid()));
    let rows = resumed.rows(id);
    assert_eq!(
        rows.len(),
        2,
        "one fresh container and one process: {rows:?}"
    );
    for (other, module) in rig.modules.iter().filter(|(other, _)| **other != id) {
        if has_placement || *other == "plain" {
            resumed.accept(other).await;
            assert!(module.process.alive() && module.helper.alive(), "{other}");
        }
    }
}

fn container_facts<'a>(rig: &'a mut Rig, id: &str) -> &'a mut live_children::ContainerIdentity {
    rig.record
        .iter_mut()
        .find(|row| row.child.module_id == id && row.child.is_cgroup_container())
        .and_then(|row| row.child.container.as_mut())
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_carried_cgroup_of_another_session_restarts_only_its_module() {
    only_the_unproven_module_restarts("harness", true, |rig| {
        *container_facts(rig, "harness").session_id.as_mut().unwrap() += 1;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_carried_cgroup_of_another_boot_restarts_only_its_module() {
    only_the_unproven_module_restarts("restarted", true, |rig| {
        let boot = container_facts(rig, "restarted").boot_id.as_mut().unwrap();
        *boot = "00000000-0000-4000-8000-000000000000".into();
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_module_outside_its_carried_cgroup_restarts_alone() {
    only_the_unproven_module_restarts("restarted", true, |rig| {
        let module = &rig.modules["restarted"];
        fake_cgroups::leave(&module.cgroup, module.process.pid());
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_a_cgroup_of_its_own_the_service_ends_the_handed_over_ones() {
    only_the_unproven_module_restarts("harness", false, |_| {}).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_module_that_cannot_be_installed_restarts_while_the_others_resume() {
    let mut rig = Rig::new("takeover-fails-for-one");
    let placement = rig.cgroups.placement.clone();
    let resumed = rig.resume(Some(&placement), Some("plain"), |_| {}).await;
    for id in ["harness", "restarted"] {
        resumed.accept(id).await;
        assert!(rig.modules[id].process.alive() && rig.modules[id].helper.alive());
    }
    until(|| resumed.report("plain") == "restarted").await;
    let plain = &rig.modules["plain"];
    assert!(!plain.process.alive() && !plain.helper.alive());
    assert!(resumed
        .pid("plain")
        .is_some_and(|pid| pid != plain.process.pid()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_takeover_that_panics_ends_only_its_module() {
    let mut rig = Rig::new("takeover-panics-for-one");
    let placement = rig.cgroups.placement.clone();
    let resumed = rig
        .resume(Some(&placement), None, |supervisor| {
            supervisor
                .roster()
                .set_admission_hook_for_test(|module, stage, _| {
                    assert!(
                        (module, stage) != ("harness", "after_resume_preparation"),
                        "this module's takeover panics"
                    );
                    true
                });
        })
        .await;
    for id in ["plain", "restarted"] {
        resumed.accept(id).await;
        assert!(rig.modules[id].process.alive() && rig.modules[id].helper.alive());
    }
    until(|| resumed.report("harness") == "stopped").await;
    let harness = &rig.modules["harness"];
    until(|| !harness.process.alive() && !harness.helper.alive()).await;
    assert_eq!(resumed.pid("harness"), None);
}

/// If the new service fails before the modules are back, the next cold start
/// leaves their processes alone until they have ended by themselves. It must
/// leave a module's carried cgroup alone as long, and end it after that.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cold_start_holds_a_carried_cgroup_as_long_as_its_module() {
    use crate::resume_tombstone::{self, ColdHold, Tombstone};
    let mut rig = Rig::new("cold-hold-carried-cgroup");
    rig.handover.reconnect_by_ms = crate::stderr_tail::unix_ms(SystemTime::now()) + 60_000;
    let owner = rig.write_record(&rig.record);
    resume_tombstone::write(
        &resume_tombstone::path_beside(owner.live_children_record()),
        &Tombstone::from_handover(&rig.handover),
    )
    .unwrap();
    let hold = ColdHold::load(&owner).unwrap();
    let placement = Some(&rig.cgroups.placement);
    let protected = hold.protected();
    live_children::sweep_orphans_with_placement(
        &owner,
        &protected,
        SweepBounds::default(),
        placement,
    )
    .await;
    let roster = crate::child_roster::ChildRoster::default();
    roster.set_cgroup_placement(placement.cloned());
    roster.record_to_owned(&owner, &protected);
    let running = tokio::spawn(hold.run(roster.clone(), SweepBounds::default()));
    tokio::time::sleep(Duration::from_millis(400)).await;
    for (id, module) in &rig.modules {
        assert!(module.process.alive() && module.helper.alive(), "{id}");
        assert!(roster.previous_instance(id).is_some(), "{id}");
    }
    for id in ["harness", "restarted"] {
        let module = &rig.modules[id];
        let pid = i32::try_from(module.process.pid()).unwrap();
        let pid = rustix::process::Pid::from_raw(pid).unwrap();
        rustix::process::kill_process(pid, rustix::process::Signal::KILL).unwrap();
        until(|| roster.previous_instance(id).is_none()).await;
        until(|| !module.helper.alive()).await;
    }
    assert!(rig.modules["plain"].helper.alive());
    running.abort();
}
