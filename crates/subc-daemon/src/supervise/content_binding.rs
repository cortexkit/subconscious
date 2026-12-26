use super::*;
use crate::config_gate::{program::ProgramLaunch, GateError};
use std::sync::atomic::{AtomicBool, Ordering};

#[cfg(all(test, unix))]
pub(super) type ContentProbe = Arc<dyn Fn() -> Result<(), GateError> + Send + Sync>;
#[cfg(all(test, unix))]
pub(super) struct ContentKillDeferral(Arc<LiveProgramBinding>);

#[cfg(all(test, unix))]
impl Drop for ContentKillDeferral {
    fn drop(&mut self) {
        self.0.kill_deferred.store(false, Ordering::Release);
        self.0.kill_container();
    }
}

pub(super) struct LiveProgramBinding {
    registration: std::sync::Weak<RegistrationSpawn>,
    launch: Mutex<ProgramLaunch>,
    process: subc_os::Process,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    adopted: Option<std::sync::Weak<live_upgrade::VerifiedChild>>,
    start: u64,
    #[cfg(target_os = "linux")]
    image_at_start: Option<subc_os::FileIdentity>,
    owner: Arc<crate::config_gate::runtime::RuntimeOwner>,
    base: subc_config::Digest,
    refused: AtomicBool,
    /// A check read the bytes that this process runs, whatever the service
    /// remembered about them. Only after that may a later check of the same
    /// process use a remembered checksum.
    #[cfg(any(target_os = "linux", windows))]
    read_in_process: AtomicBool,
    #[cfg(all(test, unix))]
    content_probe: Mutex<Option<ContentProbe>>,
    #[cfg(all(test, unix))]
    kill_deferred: AtomicBool,
    container: Option<Arc<containment::CarriedContainment>>,
    #[cfg(unix)]
    plain_group: Option<std::sync::Weak<plain_group::PlainGroup>>,
    #[cfg(target_os = "linux")]
    cgroup: Option<(subc_cgroup::Placement, String)>,
    #[cfg(windows)]
    job: Option<Arc<Mutex<subc_jobobject::JobObject>>>,
}
impl LiveProgramBinding {
    pub(super) fn expected_image(&self) -> Result<subc_os::RetainedFileIdentity, GateError> {
        self.launch
            .lock()
            .map(|launch| launch.image)
            .map_err(|_| GateError::new("program_refused", "bound launch image is unavailable"))
    }
    pub(super) fn new(
        launch: ProgramLaunch,
        child: &SupervisedChild,
        owner: Arc<crate::config_gate::runtime::RuntimeOwner>,
        base: subc_config::Digest,
    ) -> Option<Arc<Self>> {
        Some(Arc::new(Self {
            registration: child
                .registration_spawn
                .as_ref()
                .map(Arc::downgrade)
                .unwrap_or_default(),
            launch: Mutex::new(launch),
            process: subc_os::Process::open(child.pid).ok()??,
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            adopted: child.child.verified_adoptee().map(Arc::downgrade),
            start: child.process_start_time?,
            #[cfg(target_os = "linux")]
            image_at_start: child.image_at_start,
            owner,
            base,
            refused: AtomicBool::new(false),
            #[cfg(any(target_os = "linux", windows))]
            read_in_process: AtomicBool::new(false),
            #[cfg(all(test, unix))]
            content_probe: Mutex::new(None),
            #[cfg(all(test, unix))]
            kill_deferred: AtomicBool::new(false),
            container: child.child.container(),
            #[cfg(unix)]
            plain_group: child.child.plain_group.as_ref().map(Arc::downgrade),
            #[cfg(target_os = "linux")]
            cgroup: child
                .cgroup_placement
                .clone()
                .map(|placement| (placement, child.module_id.clone())),
            #[cfg(windows)]
            job: child.job.clone(),
        }))
    }
    pub(super) fn is_refused(&self) -> bool {
        self.refused.load(Ordering::Acquire)
    }

    #[cfg(all(test, target_os = "linux"))]
    pub(super) fn was_read_in_process(&self) -> bool {
        self.read_in_process.load(Ordering::Acquire)
    }
    #[cfg(all(test, target_os = "linux"))]
    pub(super) fn approve_another_image(&self, image: subc_os::FileIdentity) {
        self.launch.lock().unwrap().image = image;
    }
    #[cfg(all(test, unix))]
    pub(super) fn set_content_probe(&self, probe: ContentProbe) {
        *self.content_probe.lock().unwrap() = Some(probe);
    }
    #[cfg(all(test, unix))]
    pub(super) fn defer_kill_for_test(self: &Arc<Self>) -> ContentKillDeferral {
        self.kill_deferred.store(true, Ordering::Release);
        ContentKillDeferral(self.clone())
    }
    pub(super) fn check(&self) -> Result<(), GateError> {
        let result = self.verdict();
        if let Err(error) = &result {
            if error.code == "program_refused" {
                self.refused.store(true, Ordering::Release);
                // A refused image loses its claims before the kill can race
                // helpers or wait for the supervisor to observe process exit.
                if let Some(registration) = self.registration.upgrade() {
                    registration.retire();
                }
                let module = self
                    .launch
                    .lock()
                    .map(|launch| launch.spec.module_id.clone())
                    .ok();
                if let Some(module) = module {
                    // Publishing the hold may wait for the owner lock and a
                    // store write. Claims are already retired; delaying the kill
                    // is intentional so a concurrent check cannot let the
                    // supervisor reap the child before its refusal is recorded.
                    let _ = self.owner.record_program_refusal(
                        &module,
                        &self.base,
                        subc_config::raw_digest(error.detail.as_bytes()),
                    );
                }
                // A registration or route check can kill a child while its
                // supervisor waits. Record the refused program's admission hold
                // before the supervisor can reap that child and choose a retry.
                #[cfg(all(test, unix))]
                let kill_now = !self.kill_deferred.load(Ordering::Acquire);
                #[cfg(not(all(test, unix)))]
                let kill_now = true;
                if kill_now {
                    self.kill_container();
                    #[cfg(test)]
                    {
                        let hook = self.owner.content_kill_hook.lock().unwrap().take();
                        if let Some(hook) = hook {
                            hook();
                        }
                    }
                }
            }
        }
        result
    }

    /// Read-only content verdict for callers that own their refusal policy.
    pub(super) fn verdict(&self) -> Result<(), GateError> {
        let launch = self.launch.lock().map_err(|_| {
            GateError::new(
                "config_delivery_deferred",
                "program witness is busy or unavailable",
            )
        })?;
        if self.is_refused() {
            return Err(GateError::new("program_refused", "spawn image was refused"));
        }
        #[cfg(target_os = "linux")]
        {
            let again = self.read_in_process.load(Ordering::Acquire);
            match self.check_current(&launch, again) {
                Ok(()) if again => launch.check_files_again(true)?,
                Ok(()) => {
                    launch.check_files(true)?;
                    self.read_in_process.store(true, Ordering::Release);
                }
                // Nobody has read the bytes of a process that hides them. If it
                // shows them later, they are read whole then.
                Err(error) => {
                    self.check_hidden(&launch).ok_or(error)?;
                    launch.check_files(true)?;
                }
            }
        }
        #[cfg(windows)]
        {
            // A module signs in for each of its connections, and its program can
            // have hundreds of megabytes. Reading them each time kept a slow
            // computer busy for minutes after a start.
            let again = self.read_in_process.load(Ordering::Acquire);
            self.check_current(&launch, again)?;
            self.read_in_process.store(true, Ordering::Release);
        }
        #[cfg(not(any(target_os = "linux", windows)))]
        {
            self.check_current(&launch)?;
            launch.check_files(true)?;
        }
        Ok(())
    }
    #[cfg(windows)]
    pub(super) fn hello_accepted(&self) {
        if let Ok(mut launch) = self.launch.lock() {
            launch.release_hello_handles();
        }
    }
    /// Whether this process hides its program file, as the credential vault
    /// does, and was started with the approved one.
    ///
    /// Linux then shows the file to nobody but root. The daemon hashed the
    /// approved file before the start and saw at the start which file this very
    /// process runs. Linux lets nobody write to a file while it runs.
    #[cfg(target_os = "linux")]
    fn check_hidden(&self, launch: &ProgramLaunch) -> Option<()> {
        (self.image_at_start == Some(launch.image)
            && program_binding::hides_image(self.process.pid(), self.start))
        .then_some(())
    }
    /// `again` says that this very process passed this check before, with its
    /// program read whole.
    fn check_current(
        &self,
        launch: &ProgramLaunch,
        #[cfg(any(target_os = "linux", windows))] again: bool,
    ) -> Result<(), GateError> {
        #[cfg(all(test, unix))]
        if let Some(probe) = self.content_probe.lock().unwrap().clone() {
            probe()?;
        }
        let unavailable = || {
            GateError::new(
                "config_delivery_deferred",
                "current process image is unavailable",
            )
        };
        #[cfg(not(windows))]
        let changed = || {
            GateError::new(
                "program_refused",
                "current process content differs from the approved image",
            )
        };
        let before = self
            .process
            .observe()
            .filter(|image| image.start_time == self.start)
            .ok_or_else(unavailable)?;
        #[cfg(target_os = "linux")]
        {
            use crate::program_digests::{ReadError, PROGRAM_DIGESTS};
            const LIMIT: u64 = 512 * 1024 * 1024;
            let file = std::fs::File::open(format!("/proc/{}/exe", self.process.pid()))
                .map_err(|_| unavailable())?;
            let identity = subc_os::retained_file_identity(&file).map_err(|_| unavailable())?;
            if before.executable != Some(identity) {
                return Err(unavailable());
            }
            let bytes = if again {
                PROGRAM_DIGESTS.known_or_read(&file, LIMIT, &|| Ok(()))
            } else {
                PROGRAM_DIGESTS.read(&file, LIMIT, &|| Ok(()))
            }
            .map_err(|error| match error {
                ReadError::TooLarge => changed(),
                ReadError::Io(_) => unavailable(),
            })?;
            let actual = format!("sha256:{}", bytes.hex_digest());
            if launch
                .executable_value()?
                .get("raw")
                .and_then(|raw| raw.as_str())
                != Some(actual.as_str())
            {
                return Err(changed());
            }
            let after = self.process.observe().ok_or_else(unavailable)?;
            if after.start_time != self.start || after.executable != Some(identity) {
                return Err(unavailable());
            }
        }
        #[cfg(target_os = "macos")]
        {
            let actual = match subc_os::code_signature::process_cdhash(self.process.pid()) {
                Ok(hash) => hash
                    .0
                    .iter()
                    .map(|byte| format!("{byte:02x}"))
                    .collect::<String>(),
                Err(
                    subc_os::code_signature::SignatureError::NotSigned
                    | subc_os::code_signature::SignatureError::NotValid,
                ) => return Err(changed()),
                Err(_) => return Err(unavailable()),
            };
            if !launch
                .executable_value()?
                .get("cdhashes")
                .and_then(|hashes| hashes.as_array())
                .is_some_and(|hashes| {
                    hashes
                        .iter()
                        .any(|hash| hash.as_str() == Some(actual.as_str()))
                })
            {
                return Err(changed());
            }
            if self
                .process
                .observe()
                .is_none_or(|after| after.start_time != before.start_time)
            {
                return Err(unavailable());
            }
        }
        #[cfg(windows)]
        {
            let _ = before;
            let _ = launch.executable_value()?;
            if again {
                launch.check_files_again()?;
            } else {
                launch.check_files(false)?;
            }
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
        {
            let _ = (before, launch);
            return Err(changed());
        }
        Ok(())
    }
    fn kill_container(&self) {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if let Some(verified) = &self.adopted {
            if let Some(verified) = verified.upgrade() {
                let _ = verified.signal(rustix::process::Signal::KILL);
            }
            return;
        }
        if self
            .process
            .observe()
            .is_none_or(|image| image.start_time != self.start)
        {
            return;
        }
        if let Some(container) = &self.container {
            container.hard_kill();
        }
        #[cfg(target_os = "linux")]
        if let Some((placement, name)) = &self.cgroup {
            kill_module_cgroup(Some(placement), name);
        }
        #[cfg(unix)]
        if let Some(group) = self.plain_group.as_ref().and_then(std::sync::Weak::upgrade) {
            let _ = group.signal(rustix::process::Signal::KILL);
        }
        #[cfg(windows)]
        if let Some(job) = &self.job {
            if let Ok(job) = job.lock() {
                let _ = job.terminate();
            }
        }
        let _ = self.process.signal(subc_os::Signal::Kill);
    }

    #[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
    pub(super) fn kill_for_test(&self) {
        self.kill_container();
    }
}
