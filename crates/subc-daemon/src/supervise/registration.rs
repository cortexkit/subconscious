//! Per-launch registration, tracked separately from nonce checks keyed by module ID.
//! Locks only protect snapshots; neither service nor launch waits hold them.

#[cfg(test)]
#[path = "registration_read_tests.rs"]
mod read_tests;
#[cfg(all(test, target_os = "linux"))]
#[path = "retirement_tests.rs"]
mod retirement_tests;
#[cfg(all(test, unix))]
#[path = "registration_review_tests.rs"]
mod review_tests;

use super::*;
use std::collections::BTreeSet;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Weak,
};

/// The refusal code for any registration operation that reaches a spawn whose
/// exit has been observed. Terminal: the channel never carries authority again.
pub(crate) const REGISTRATION_CHANNEL_CLOSED: &str = "registration_channel_closed";

/// What a consumer's launch nonce attests, from
/// [`SupervisorHandle::attest_spawned_consumer`].
#[derive(Debug)]
pub(crate) enum NonceAttestation {
    /// The nonce does not attest the module, or the launch it was minted for
    /// had an authority record that is gone.
    Refused,
    /// The nonce attests the module and no launch was ever recorded for it,
    /// so the consumer is the module with no spawn record behind it.
    Unrecorded,
    /// The nonce attests the module through this launch's record.
    Spawn(Arc<crate::spawn_authority::SpawnAuthorityRecord>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LaunchState {
    Pending,
    // The inherited channel closed before the launch was admitted. A launch
    // whose registration is not bound to this channel may still register over
    // the daemon's endpoint with its launch nonce (see
    // `retire_registration_channel`), so that HELLO must still wait for the
    // supervisor to admit or refuse the launch.
    PendingChannelClosed,
    Ready,
    Dead,
}

impl LaunchState {
    fn pending(self) -> bool {
        matches!(self, Self::Pending | Self::PendingChannelClosed)
    }

    fn channel_closed(self) -> bool {
        matches!(self, Self::PendingChannelClosed | Self::Dead)
    }
}

#[cfg(test)]
#[derive(Debug)]
struct RetirementPause {
    reached: tokio::sync::oneshot::Sender<()>,
    release: std::sync::mpsc::Receiver<()>,
}

#[derive(Debug)]
pub(crate) struct RegistrationSpawn {
    pub(crate) incarnation: String,
    pub(super) binding_key: program_binding::ProgramBindingKey,
    pub(crate) claims: std::sync::OnceLock<Arc<crate::control::claims::LaunchClaims>>,
    pub(crate) module_id: String,
    /// This launch's authority record, created with it. It dies in the same
    /// retirement step that ends the channel and voids the claims.
    pub(crate) authority: Arc<crate::spawn_authority::SpawnAuthorityRecord>,
    pub(crate) resume_token_record: std::sync::OnceLock<crate::child_roster::ResumeTokenRecord>,
    pub(crate) resume_witnesses: Mutex<Option<resume_hello::ResumeWitnesses>>,
    pub(super) role: SpawnRole,
    hello_seen: AtomicBool,
    registered: AtomicBool,
    nonce_registered: AtomicBool,
    deadline: std::sync::OnceLock<Instant>,
    launch: tokio::sync::watch::Sender<LaunchState>,
    retired: tokio::sync::Notify,
    transition: Mutex<()>,
    primary_sink: Mutex<Option<crate::FrameSink>>,
    #[cfg(test)]
    retirement_pause: Mutex<Option<RetirementPause>>,
    #[cfg(unix)]
    endpoint: Mutex<Option<std::os::unix::net::UnixStream>>,
    #[cfg(windows)]
    endpoint: Mutex<Option<subc_os::registration_channel::RegistrationPipeShutdown>>,
    /// Set at the start for a launch under an approval, and later for a process
    /// that is taken over when Settings protection goes on.
    binding: std::sync::OnceLock<ProgramBindingPublication>,
    requires_binding: bool,
    /// A consumer named this launch by its nonce. With Settings protection on,
    /// no start gets a nonce, so such a process can't be taken over.
    nonce_consumer: AtomicBool,
    /// Set for a process that an in-place upgrade handed over: the digest of
    /// the settings that it was given first, if its first service knew them.
    handed_over_settings: std::sync::OnceLock<Option<[u8; 32]>>,
    #[cfg(test)]
    start_forgotten: AtomicBool,
    pub(super) identity: std::sync::OnceLock<ProcessIdentity>,
    #[cfg(windows)]
    pub(crate) app_launch_caller: std::sync::OnceLock<Arc<subc_os::SpawnedImage>>,
    connections: Weak<Mutex<HashMap<ConnectionId, Arc<RegistrationSpawn>>>>,
}

impl RegistrationSpawn {
    #[cfg(all(test, unix))]
    pub(super) fn set_wire_deadline_for_test(&self, deadline: Instant) {
        let _ = self.deadline.set(deadline);
    }
    #[cfg(all(test, unix))]
    pub(crate) fn set_content_probe_for_test(&self, probe: content_binding::ContentProbe) {
        self.binding.get().unwrap().set_content_probe(probe);
    }
    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn was_read_in_process_for_test(&self) -> bool {
        self.binding.get().unwrap().was_read_in_process()
    }
    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn approve_another_image_for_test(&self, image: subc_os::FileIdentity) {
        self.binding.get().unwrap().approve_another_image(image);
    }
    #[cfg(all(test, unix))]
    pub(crate) fn defer_content_kill_for_test(&self) -> impl Drop {
        self.binding.get().unwrap().defer_content_kill_for_test()
    }

    #[cfg(all(test, unix))]
    pub(crate) fn content_was_refused_for_test(&self) -> bool {
        self.binding.get().unwrap().content_was_refused()
    }
    #[cfg(test)]
    pub(super) fn new(
        handle: &SupervisorHandle,
        module: &str,
        role: SpawnRole,
        binding: Option<ProgramBindingPublication>,
    ) -> Arc<Self> {
        let required = binding.is_some();
        Self::new_with_binding_requirement(handle, module, role, binding, required)
    }

    pub(super) fn new_with_binding_requirement(
        handle: &SupervisorHandle,
        module: &str,
        role: SpawnRole,
        binding: Option<ProgramBindingPublication>,
        requires_binding: bool,
    ) -> Arc<Self> {
        let binding_key = binding
            .as_ref()
            .map(|binding| binding.channel_key())
            .unwrap_or_else(|| program_binding::ProgramBindingKey::new(handle));
        // The spawn generation names this launch from now on, so a candidate
        // that registers and opens routes before cutover attests the same
        // number it keeps after promotion.
        let (incarnation, generation) = handle.spawn_events.allocate_generation(module);
        Self::create(
            handle,
            module,
            role,
            binding,
            requires_binding,
            binding_key,
            incarnation,
            generation,
        )
    }

    /// Rebuild an unregistered launch from its validated binding key and
    /// generation. Only `supervise::live_upgrade` imports generations; new
    /// spawns allocate their own.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn adopted_from_handover(
        handle: &SupervisorHandle,
        module: &str,
        role: SpawnRole,
        binding: Option<ProgramBindingPublication>,
        binding_key: program_binding::ProgramBindingKey,
        generation: u64,
    ) -> Arc<Self> {
        handle
            .spawn_events
            .reserve_adopted_generation(module, generation);
        let incarnation = binding_key.incarnation.clone();
        let required = binding.is_some();
        Self::create(
            handle,
            module,
            role,
            binding,
            required,
            binding_key,
            incarnation,
            generation,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn create(
        handle: &SupervisorHandle,
        module: &str,
        role: SpawnRole,
        binding: Option<ProgramBindingPublication>,
        requires_binding: bool,
        binding_key: program_binding::ProgramBindingKey,
        incarnation: String,
        generation: u64,
    ) -> Arc<Self> {
        let (launch, _) = tokio::sync::watch::channel(LaunchState::Pending);
        let spawn = Arc::new(Self {
            incarnation: binding_key.incarnation.clone(),
            binding_key,
            claims: std::sync::OnceLock::new(),
            module_id: module.into(),
            authority: crate::spawn_authority::SpawnAuthorityRecord::new(
                incarnation,
                generation,
                module,
            ),
            resume_token_record: Default::default(),
            resume_witnesses: Default::default(),
            role,
            hello_seen: AtomicBool::new(false),
            registered: AtomicBool::new(false),
            nonce_registered: AtomicBool::new(false),
            deadline: std::sync::OnceLock::new(),
            launch,
            retired: tokio::sync::Notify::new(),
            transition: Mutex::new(()),
            primary_sink: Mutex::new(None),
            #[cfg(test)]
            retirement_pause: Mutex::new(None),
            #[cfg(any(unix, windows))]
            endpoint: Mutex::new(None),
            binding: binding.map_or_else(Default::default, Into::into),
            requires_binding,
            nonce_consumer: AtomicBool::new(false),
            handed_over_settings: Default::default(),
            #[cfg(test)]
            start_forgotten: AtomicBool::new(false),
            identity: std::sync::OnceLock::new(),
            #[cfg(windows)]
            app_launch_caller: std::sync::OnceLock::new(),
            connections: Arc::downgrade(&handle.registration_connections),
        });
        if let Some(binding) = spawn.binding.get() {
            binding.attach_registration(&spawn);
        }
        let mut launches = handle
            .registration_launches
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        launches.retain(|launch| launch.strong_count() != 0);
        launches.push(Arc::downgrade(&spawn));
        spawn
    }

    pub(crate) fn bind(self: &Arc<Self>, connection: ConnectionId) {
        if let Some(connections) = self.connections.upgrade() {
            connections
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .insert(connection, self.clone());
        }
    }

    pub(super) fn ready(&self) {
        self.launch.send_if_modified(|state| {
            *state = match *state {
                LaunchState::Pending => LaunchState::Ready,
                LaunchState::PendingChannelClosed => LaunchState::Dead,
                _ => return false,
            };
            true
        });
    }
    pub(super) fn refuse(&self) {
        self.retire();
    }
    /// The one retirement step, run at the first exit observation (and when
    /// the launch is refused or its primary registration ends): the authority
    /// record dies, the claims are voided, the channel is shut and the epoch
    /// is bumped, synchronously and before the caller's next await.
    pub(crate) fn retire(&self) {
        self.retire_transition(
            self.transition.lock().unwrap_or_else(|p| p.into_inner()),
            true,
        );
    }

    /// End the inherited transport without ending a legacy launch that may
    /// still register by nonce. Once a child registers here, or the gate
    /// requires this channel to bind registration to its admitted executable,
    /// losing the transport ends its authority.
    pub(crate) fn retire_registration_channel(&self) {
        let transition = self.transition.lock().unwrap_or_else(|p| p.into_inner());
        if !self.nonce_registered.load(Ordering::Acquire) {
            self.retire_transition(transition, self.registered() || self.requires_binding());
        }
    }

    // HELLO publication holds the transition guard, so retirement cannot miss
    // the primary sink or race a replacement into this slot after Dead.
    pub(crate) fn bind_primary_sink(&self, sink: crate::FrameSink) {
        *self.primary_sink.lock().unwrap_or_else(|p| p.into_inner()) = Some(sink);
    }

    pub(crate) fn end_primary_registration(&self) {
        let _transition = self.transition.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(claims) = self.claims.get() {
            claims.end_primary_registration();
        }
    }

    pub(crate) fn retire_unused(&self) {
        let transition = self.transition.lock().unwrap_or_else(|p| p.into_inner());
        if !self.registered() {
            self.nonce_registered.store(true, Ordering::Release);
            // The spawn registered by nonce instead: only its unused channel
            // ends. Its authority record stays live for its nonce consumers.
            self.retire_transition(transition, false);
        }
    }

    fn retire_transition(&self, transition: std::sync::MutexGuard<'_, ()>, ends_authority: bool) {
        let revoked;
        // Marking the record dead comes first; dropping the fence at the end
        // of this block bumps its epoch after the claims and channel ended.
        let authority_fence = ends_authority
            .then(|| self.authority.begin_retirement())
            .flatten();
        if authority_fence.is_some() {
            self.retired.notify_waiters();
        }
        {
            if !self.launch.send_if_modified(|state| {
                *state = match (*state, ends_authority) {
                    (LaunchState::Dead, _) | (LaunchState::PendingChannelClosed, false) => {
                        return false;
                    }
                    (LaunchState::Pending, false) => LaunchState::PendingChannelClosed,
                    _ => LaunchState::Dead,
                };
                true
            }) {
                return;
            }
            if let Some(primary) = self
                .primary_sink
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .take()
            {
                primary.terminate_ingress();
                primary.terminate_egress();
            }
            revoked = self.claims.get().map(|claims| claims.revoke());
            #[cfg(any(unix, windows))]
            if let Some(endpoint) = self
                .endpoint
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .take()
            {
                #[cfg(unix)]
                let _ = endpoint.shutdown(std::net::Shutdown::Both);
                #[cfg(windows)]
                endpoint.shutdown();
            }
        }
        drop(authority_fence);
        drop(transition);
        #[cfg(test)]
        if let Some(pause) = self.retirement_pause.lock().unwrap().take() {
            let _ = pause.reached.send(());
            let _ = pause.release.recv_timeout(Duration::from_secs(5));
        }
        if let (Some(claims), Some(revoked)) = (self.claims.get(), revoked) {
            claims.close_revoked(revoked);
        }
        if let Some(binding) = self.binding.get() {
            binding.retire();
        }
    }

    pub(crate) async fn wait_launch(&self) {
        let mut state = self.launch.subscribe();
        while state.borrow_and_update().pending() {
            if state.changed().await.is_err() {
                break;
            }
        }
    }

    pub(crate) fn launch_ready(&self) -> bool {
        *self.launch.borrow() == LaunchState::Ready
    }

    pub(crate) fn deadline(&self) -> Instant {
        *self
            .deadline
            .get()
            .expect("served registration has a spawn deadline")
    }

    pub(crate) fn registered(&self) -> bool {
        self.registered.load(Ordering::Acquire)
    }

    /// Serialize the registry/forwarding publication with synchronous retirement.
    /// Image verification happens before this lock; only snapshot writes follow it.
    pub(crate) fn begin_publication(&self) -> Result<std::sync::MutexGuard<'_, ()>, &'static str> {
        let guard = self.transition.lock().unwrap_or_else(|p| p.into_inner());
        if !self.launch_ready() {
            return Err(REGISTRATION_CHANNEL_CLOSED);
        }
        Ok(guard)
    }

    pub(crate) async fn registration_expired(&self) {
        tokio::time::sleep_until(self.deadline()).await;
        if self.registered.load(Ordering::Acquire) {
            std::future::pending::<()>().await;
        }
    }

    pub(crate) async fn wait_closed(&self) {
        let mut state = self.launch.subscribe();
        loop {
            if state.borrow_and_update().channel_closed() {
                return;
            }
            if state.changed().await.is_err() {
                return;
            }
        }
    }

    pub(super) async fn wait_retired(&self) {
        let retired = self.retired.notified();
        if self.authority.alive() {
            retired.await;
        }
    }

    pub(crate) async fn wait_registration_failure(&self) {
        // A launch without a required program binding can still register by
        // nonce through an older SDK. Closing its unused channel is not a
        // registration failure.
        if !self.requires_binding() {
            std::future::pending::<()>().await;
        }
        self.wait_closed().await;
        if self.registered() || self.nonce_registered.load(Ordering::Acquire) {
            std::future::pending::<()>().await;
        }
    }

    pub(crate) fn admit_hello(&self, module: Option<&str>) -> Result<(), &'static str> {
        if self.hello_seen.swap(true, Ordering::AcqRel) {
            return Err("registration_channel_hello_repeated");
        }
        if module != Some(self.module_id.as_str()) {
            return Err("registration_channel_module_mismatch");
        }
        self.check()
    }

    pub(crate) fn check(&self) -> Result<(), &'static str> {
        self.check_state()?;
        if self
            .binding
            .get()
            .is_some_and(|binding| binding.check().is_err())
        {
            return Err("program_refused");
        }
        Ok(())
    }

    pub(crate) fn verdict(&self) -> Result<(), &'static str> {
        self.check_state()?;
        if self
            .binding
            .get()
            .is_some_and(|binding| binding.verdict().is_err())
        {
            return Err("program_refused");
        }
        self.check_state()
    }

    fn check_state(&self) -> Result<(), &'static str> {
        match *self.launch.borrow() {
            LaunchState::PendingChannelClosed | LaunchState::Dead => {
                return Err(REGISTRATION_CHANNEL_CLOSED);
            }
            LaunchState::Pending => return Err("config_delivery_deferred"),
            LaunchState::Ready => {}
        }
        if self.requires_binding && !self.has_program_binding() {
            return Err("program_refused");
        }
        Ok(())
    }

    pub(crate) fn has_program_binding(&self) -> bool {
        self.binding.get().is_some()
    }

    fn requires_binding(&self) -> bool {
        self.requires_binding || self.has_program_binding()
    }

    /// Bind this running launch to the program that has just been approved, as
    /// a start under the approval would have been from the beginning. Returns
    /// `false` when the launch has ended or has a binding.
    pub(super) fn take_binding(self: &Arc<Self>, binding: ProgramBindingPublication) -> bool {
        let _transition = self.transition.lock().unwrap_or_else(|p| p.into_inner());
        if !self.launch_ready() || self.has_program_binding() {
            return false;
        }
        binding.attach_registration(self);
        self.binding.set(binding).is_ok()
    }

    pub(super) fn has_nonce_consumer(&self) -> bool {
        self.nonce_consumer.load(Ordering::Acquire)
    }

    /// Make this launch look like one that an older service handed over.
    #[cfg(all(test, unix, feature = "test-support"))]
    pub(crate) fn forget_start_for_test(&self) {
        self.start_forgotten.store(true, Ordering::Release);
    }

    #[cfg(all(test, unix, feature = "test-support"))]
    pub(crate) fn hand_over_settings_for_test(&self, first: Option<[u8; 32]>) {
        self.note_handed_over_settings(first);
    }

    #[cfg(test)]
    pub(super) fn start_forgotten_for_test(&self) -> bool {
        self.start_forgotten.load(Ordering::Acquire)
    }

    pub(super) fn handed_over_settings(&self) -> Option<Option<[u8; 32]>> {
        self.handed_over_settings.get().copied()
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) fn note_handed_over_settings(&self, settings: Option<[u8; 32]>) {
        let _ = self.handed_over_settings.set(settings);
    }

    pub(super) fn note_nonce_consumer(&self) {
        self.nonce_consumer.store(true, Ordering::Release);
    }

    pub(crate) fn is_candidate(&self) -> bool {
        self.role == SpawnRole::SwapCandidate
    }

    pub(crate) fn hello_accepted(&self) {
        self.registered.store(true, Ordering::Release);
        #[cfg(windows)]
        if let Some(binding) = self.binding.get() {
            binding.hello_accepted();
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct RegistrationService {
    router: Weak<crate::Router>,
    auth: crate::server::ServerAuth,
}

impl SupervisorHandle {
    /// Includes warming and not-yet-registered launches, not just the active slot.
    pub(crate) fn spawn_authority_records_for_module(
        &self,
        module: &str,
    ) -> Vec<Arc<crate::spawn_authority::SpawnAuthorityRecord>> {
        self.registration_launches
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .filter_map(Weak::upgrade)
            .filter(|spawn| spawn.module_id == module)
            .map(|spawn| spawn.authority.clone())
            .collect()
    }
    /// The daemon incarnation spawn generations and authority records belong to.
    pub(crate) fn daemon_incarnation(&self) -> String {
        self.spawn_events
            .0
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .daemon_incarnation
            .clone()
    }

    /// Remember which launch the nonce just minted for `spawn` belongs to. A
    /// launch that received no nonce (a gated, channel-only launch) records
    /// nothing.
    pub(super) fn record_nonce_launch(&self, spawn: &Arc<RegistrationSpawn>) {
        let nonce = match spawn.role {
            SpawnRole::Plain => self
                .spawn_nonces
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .get(&spawn.module_id)
                .cloned(),
            SpawnRole::SwapCandidate => self
                .swaps
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .get(&spawn.module_id)
                .map(|swap| swap.candidate_nonce.clone()),
        };
        let Some(nonce) = nonce.filter(|nonce| !nonce.is_empty()) else {
            return;
        };
        let current = self.current_launch_nonces();
        let mut launches = self
            .nonce_launches
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        launches.retain(|nonce, (_, launch)| launch.strong_count() != 0 || current.contains(nonce));
        launches.insert(nonce, (spawn.module_id.clone(), Arc::downgrade(spawn)));
    }

    /// Every nonce that can still authorize a consumer: each module's recorded
    /// spawn nonce and both nonces of each open swap.
    fn current_launch_nonces(&self) -> std::collections::HashSet<String> {
        let mut current = self
            .spawn_nonces
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .values()
            .cloned()
            .collect::<std::collections::HashSet<_>>();
        for swap in self
            .swaps
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .values()
        {
            current.insert(swap.candidate_nonce.clone());
            current.extend(swap.incumbent_nonce.clone());
        }
        current
    }

    /// What a consumer presenting `presented` as `module_id`'s launch nonce
    /// attests, decided in one step: the launch the nonce was minted for is
    /// resolved first and held, then the nonce is authorized exactly as
    /// `spawned_consumer_authorized` decides. A launch that ends, or a nonce
    /// that is withdrawn, after that step is caught later by the record's own
    /// liveness, never turned into a principal with no record.
    pub(crate) fn attest_spawned_consumer(
        &self,
        module_id: &str,
        presented: &str,
    ) -> NonceAttestation {
        if let Some(record) = self.resumed_nonce_consumer(module_id, presented) {
            return NonceAttestation::Spawn(record);
        }
        let recorded = self
            .nonce_launches
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(presented)
            .map(|(module, launch)| (module.clone(), launch.upgrade()));
        if !self.spawned_consumer_authorized(module_id, presented) {
            return NonceAttestation::Refused;
        }
        match recorded {
            // No launch was ever recorded for this nonce: the legacy launch
            // nonce with no registration spawn behind it.
            None => NonceAttestation::Unrecorded,
            Some((module, Some(spawn))) if module == module_id => {
                spawn.note_nonce_consumer();
                NonceAttestation::Spawn(spawn.authority.clone())
            }
            // The nonce's launch had a record and it is gone, or the launch
            // belongs to another module. Either way the record that would
            // fence this consumer is not there, so it attests nothing.
            Some(_) => NonceAttestation::Refused,
        }
    }

    /// Resolve only a nonce minted for the current ordinary launch or swap
    /// candidate. A carried nonce hash is consumer identity, not HELLO authority.
    pub(crate) fn nonce_hello_spawn(
        &self,
        module_id: &str,
        nonce: &str,
    ) -> Option<Arc<RegistrationSpawn>> {
        let spawn = self
            .nonce_launches
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(nonce)
            .filter(|(module, _)| module == module_id)
            .and_then(|(_, spawn)| spawn.upgrade())?;
        self.spawned_consumer_authorized(module_id, nonce)
            .then_some(spawn)
    }

    /// The launch whose unused channel a successful legacy HELLO replaces.
    /// Capture it before queuing the ACK: a launch of the same module that
    /// starts later hasn't been replaced by this registration.
    pub(crate) fn registration_launch(
        &self,
        module: &str,
        candidate: bool,
    ) -> Option<Arc<RegistrationSpawn>> {
        self.registration_launches
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .rev()
            .filter_map(Weak::upgrade)
            .find(|spawn| spawn.module_id == module && spawn.is_candidate() == candidate)
    }

    /// Whether the module's current process was started and hasn't registered yet. What is
    /// known of its registration then still belongs to the process before it.
    pub(crate) fn has_yet_to_register(&self, module: &str) -> bool {
        self.registration_launch(module, false)
            .is_some_and(|spawn| {
                !spawn.registered() && !spawn.nonce_registered.load(Ordering::Acquire)
            })
    }

    #[cfg(test)]
    pub(crate) fn capture_registration_channels_for_test(&self) {
        *self.registration_test_channels.lock().unwrap() = Some(Vec::new());
    }

    #[cfg(test)]
    pub(crate) fn registration_for_test(&self, module: &str) -> Option<Arc<RegistrationSpawn>> {
        self.registration_test_channels
            .lock()
            .unwrap()
            .as_ref()?
            .iter()
            .rev()
            .find(|(spawn, _)| spawn.module_id == module)
            .map(|(spawn, _)| spawn.clone())
    }

    #[cfg(test)]
    pub(crate) fn registration_proof_for_test(&self, module: &str) -> Option<RegistrationProof> {
        let Some(channel) = self.registration_for_test(module) else {
            return self.spawn_nonce(module).map(Into::into);
        };
        Some(RegistrationProof {
            key: channel
                .binding
                .get()
                .map(|binding| binding.key_for_test())
                .unwrap_or_else(|| format!("channel-fixture:{:p}", Arc::as_ptr(&channel))),
            channel: Some(channel),
        })
    }

    #[cfg(test)]
    pub(crate) fn candidate_registration_proof_for_test(
        &self,
        module: &str,
    ) -> Option<RegistrationProof> {
        let channel = self.registration_for_test(module)?;
        if !channel.is_candidate() {
            return None;
        }
        Some(RegistrationProof {
            key: channel.binding.get()?.key_for_test(),
            channel: Some(channel),
        })
    }
    /// Both proofs name the registration connection, not merely its module ID.
    /// A process birth identity ties a channel to the current launch snapshot,
    /// excluding candidates before promotion and incumbents after promotion.
    pub(crate) fn registration_is_current_live(
        &self,
        registry: &Registry,
        module: &str,
        connection: ConnectionId,
        nonce: Option<&str>,
    ) -> bool {
        if !self.registration_snapshot_is_current_live(registry, module, connection, nonce) {
            return false;
        }
        if self
            .registration_spawn(connection)
            .is_some_and(|spawn| spawn.verdict().is_err())
        {
            return false;
        }
        self.registration_snapshot_is_current_live(registry, module, connection, nonce)
    }

    pub(crate) fn registration_snapshot_is_current_live(
        &self,
        registry: &Registry,
        module: &str,
        connection: ConnectionId,
        nonce: Option<&str>,
    ) -> bool {
        self.registration_matches_launch(
            registry,
            module,
            connection,
            nonce,
            SupervisedModule::current_launch,
        )
    }

    /// The same without waiting, for the reader of a connection, which mustn't
    /// hold up the module's next request. `false` can also mean that somebody
    /// else had the launch record at that moment.
    pub(crate) fn registration_is_seen_live(
        &self,
        registry: &Registry,
        module: &str,
        connection: ConnectionId,
        nonce: Option<&str>,
    ) -> bool {
        self.registration_matches_launch(
            registry,
            module,
            connection,
            nonce,
            SupervisedModule::resource_launch,
        )
    }

    fn registration_matches_launch(
        &self,
        registry: &Registry,
        module: &str,
        connection: ConnectionId,
        nonce: Option<&str>,
        launch: impl FnOnce(&SupervisedModule) -> Option<ResourceLaunch>,
    ) -> bool {
        if !registry
            .get_module(module)
            .ok()
            .flatten()
            .is_some_and(|registration| registration.connection_id == connection)
        {
            return false;
        }
        let Some(child) = self.get(module) else {
            return false;
        };
        let Some(launch) = launch(&child) else {
            return false;
        };
        if !launch.enabled || !launch.alive {
            return false;
        }
        if let Some(spawn) = self.registration_spawn(connection) {
            return spawn.module_id == module
                && spawn.check_state().is_ok()
                && (!self.module_is_gated(module) || spawn.has_program_binding())
                && spawn.identity.get().is_some_and(|identity| {
                    launch.pid == Some(identity.pid) && launch.start == Some(identity.start_time)
                });
        }
        if self.module_is_gated(module) {
            return false;
        }
        nonce.is_some_and(|presented| {
            self.spawn_nonce(module).is_some_and(|current| {
                !presented.is_empty() && constant_time_eq(current.as_bytes(), presented.as_bytes())
            })
        })
    }

    pub(crate) fn install_registration_service(
        &self,
        router: Weak<crate::Router>,
        auth: crate::server::ServerAuth,
    ) {
        let mut service = self
            .registration_service
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        debug_assert!(service.is_none(), "registration service installed twice");
        if service.is_none() {
            *service = Some(RegistrationService { router, auth });
        }
    }

    pub(crate) fn registration_spawn(
        &self,
        connection: ConnectionId,
    ) -> Option<Arc<RegistrationSpawn>> {
        self.registration_connections
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&connection)
            .cloned()
    }

    pub(crate) fn forget_registration_connection(&self, connection: ConnectionId) {
        self.registration_connections
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&connection);
    }

    #[cfg(any(unix, windows))]
    pub(super) fn serve_registration(
        &self,
        channel: SpawnRegistrationChannel,
        spawn: Arc<RegistrationSpawn>,
        pid: u32,
        deadline: Instant,
    ) {
        let _ = spawn.deadline.set(deadline);
        #[cfg(unix)]
        let endpoint = channel.try_clone();
        #[cfg(windows)]
        let endpoint = channel.shutdown_handle();
        match endpoint {
            Ok(endpoint) => {
                let _transition = spawn.transition.lock().unwrap_or_else(|p| p.into_inner());
                if spawn.launch.borrow().channel_closed() {
                    #[cfg(test)]
                    eprintln!(
                        "the launch of {} was over before its channel was served",
                        spawn.module_id
                    );
                    #[cfg(unix)]
                    let _ = endpoint.shutdown(std::net::Shutdown::Both);
                    #[cfg(windows)]
                    endpoint.shutdown();
                    return;
                }
                *spawn.endpoint.lock().unwrap_or_else(|p| p.into_inner()) = Some(endpoint);
            }
            Err(_error) => {
                #[cfg(test)]
                eprintln!(
                    "the channel of {} can't be copied: {_error}",
                    spawn.module_id
                );
                spawn.retire_registration_channel();
                return;
            }
        }
        #[cfg(test)]
        {
            let mut captured = self.registration_test_channels.lock().unwrap();
            if let Some(channels) = &mut *captured {
                channels.push((
                    spawn,
                    super::CapturedRegistrationEndpoint { _channel: channel },
                ));
                return;
            }
        }
        let service = self
            .registration_service
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let Some((router, auth)) =
            service.and_then(|service| Some((service.router.upgrade()?, service.auth)))
        else {
            // This transport cannot authorize registration. A legacy launch
            // may still use its nonce; a channel-only launch loses authority.
            spawn.retire_registration_channel();
            #[cfg(unix)]
            let _ = channel.shutdown(std::net::Shutdown::Both);
            return;
        };
        tokio::spawn(async move {
            let serve = async {
                #[cfg(unix)]
                let stream = {
                    let _ = pid;
                    channel.set_nonblocking(true)?;
                    tokio::net::UnixStream::from_std(channel)?
                };
                #[cfg(windows)]
                let stream = {
                    tokio::task::spawn_blocking(move || {
                        channel.accept_tokio_pipe_server(pid, deadline.into_std())
                    })
                    .await
                    .map_err(io::Error::other)??
                };
                let _ = crate::server::handle_connection_with_origin(
                    RegistrationStream {
                        stream,
                        spawn: spawn.clone(),
                    },
                    router,
                    auth,
                    crate::server::LocalOrigin::RegistrationChannel(spawn.clone()),
                )
                .await;
                Ok::<(), io::Error>(())
            };
            let _ = serve.await;
            spawn.retire_registration_channel();
        });
    }
}

// End registration at the transport's first EOF, including during authentication
// or frame decoding, without waiting for the connection loop to unwind. Legacy
// nonce authority survives an unused channel's closure. An Interrupted I/O read
// error skips only this revoke; connection cleanup still ends registration.
struct RegistrationStream<S> {
    stream: S,
    spawn: Arc<RegistrationSpawn>,
}

impl<S: tokio::io::AsyncRead + Unpin> tokio::io::AsyncRead for RegistrationStream<S> {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        let this = self.get_mut();
        let before = buf.filled().len();
        let can_read = buf.remaining() != 0;
        let result = std::pin::Pin::new(&mut this.stream).poll_read(cx, buf);
        let ended = match &result {
            std::task::Poll::Ready(Ok(())) => can_read && buf.filled().len() == before,
            std::task::Poll::Ready(Err(error)) => error.kind() != io::ErrorKind::Interrupted,
            std::task::Poll::Pending => false,
        };
        if ended {
            this.spawn.retire_registration_channel();
        }
        result
    }
}

impl<S: tokio::io::AsyncWrite + Unpin> tokio::io::AsyncWrite for RegistrationStream<S> {
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<io::Result<usize>> {
        std::pin::Pin::new(&mut self.get_mut().stream).poll_write(cx, buf)
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        std::pin::Pin::new(&mut self.get_mut().stream).poll_flush(cx)
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        std::pin::Pin::new(&mut self.get_mut().stream).poll_shutdown(cx)
    }
}

/// A unit fixture owns the daemon endpoint while it dispatches HELLO directly,
/// without a socket reader. Its table key locates a channel; it is not sent as a
/// launch nonce. Full transport tests use the authenticated service instead.
#[cfg(test)]
#[derive(Clone, Debug)]
pub(crate) struct RegistrationProof {
    key: String,
    channel: Option<Arc<RegistrationSpawn>>,
}
#[cfg(test)]
impl std::ops::Deref for RegistrationProof {
    type Target = str;
    fn deref(&self) -> &str {
        &self.key
    }
}
#[cfg(test)]
impl PartialEq for RegistrationProof {
    fn eq(&self, other: &Self) -> bool {
        self.key == other.key
    }
}
#[cfg(test)]
impl From<String> for RegistrationProof {
    fn from(key: String) -> Self {
        Self { key, channel: None }
    }
}
#[cfg(test)]
impl From<&str> for RegistrationProof {
    fn from(key: &str) -> Self {
        key.to_owned().into()
    }
}
#[cfg(test)]
impl RegistrationProof {
    pub(crate) fn bind(&self, connection: ConnectionId) {
        if let Some(channel) = &self.channel {
            channel.bind(connection);
        }
    }
    pub(crate) fn nonce(&self) -> Option<String> {
        self.channel.is_none().then(|| self.key.clone())
    }
    #[cfg(target_os = "linux")]
    pub(crate) fn as_str(&self) -> &str {
        &self.key
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use subc_protocol::{Frame, FrameType};

    fn hello(module: &str) -> Frame {
        let manifest = subc_protocol::manifest::ModuleManifest::builder(module, "0.1.0")
            .protocol_ver(subc_protocol::PROTOCOL_VERSION)
            .build();
        Frame::build(
            FrameType::Hello,
            subc_protocol::Flags::new(false, subc_protocol::Priority::Interactive, false),
            0,
            0,
            10,
            serde_json::to_vec(
                &json!({"protocol_ver": subc_protocol::PROTOCOL_VERSION, "manifest": manifest}),
            )
            .unwrap(),
        )
        .unwrap()
    }

    fn code(frames: &[Frame]) -> String {
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].header.ty, FrameType::Error);
        serde_json::from_slice::<serde_json::Value>(&frames[0].body).unwrap()["code"]
            .as_str()
            .unwrap()
            .into()
    }

    fn setup() -> (SupervisorHandle, Arc<Registry>, crate::ControlHandler) {
        let handle = SupervisorHandle::new();
        let registry = Arc::new(Registry::default());
        let control = crate::ControlHandler::new(registry.clone()).with_supervisor(handle.clone());
        (handle, registry, control)
    }

    fn bound(handle: &SupervisorHandle, id: u64, role: SpawnRole) -> Arc<RegistrationSpawn> {
        let spawn = RegistrationSpawn::new(handle, "channel-module", role, None);
        spawn.ready();
        spawn.bind(ConnectionId::new(id));
        spawn
    }

    #[cfg(unix)]
    async fn hello_rollback_case(candidate: bool) {
        let worker = if candidate {
            "supervise::registration::tests::candidate_hello_forwarding_rollback_worker"
        } else {
            "supervise::registration::tests::ordinary_hello_forwarding_rollback_worker"
        };
        let mut child = tokio::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", worker, "--ignored", "--nocapture"])
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let result = tokio::time::timeout(Duration::from_secs(5), child.wait()).await;
        if result.is_err() {
            let _ = child.kill().await;
            let _ = child.wait().await;
        }
        assert!(matches!(result, Ok(Ok(status)) if status.success()),
            "channel HELLO rollback must finish and allow later retirement within the subprocess deadline");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ordinary_channel_hello_rollback_does_not_reenter_transition() {
        hello_rollback_case(false).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn candidate_channel_hello_rollback_does_not_reenter_transition() {
        hello_rollback_case(true).await;
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "subprocess fixture; invoked only by the bounded rollback tests"]
    async fn ordinary_hello_forwarding_rollback_worker() {
        hello_forwarding_rollback_worker(false).await;
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "subprocess fixture; invoked only by the bounded rollback tests"]
    async fn candidate_hello_forwarding_rollback_worker() {
        hello_forwarding_rollback_worker(true).await;
    }

    #[cfg(unix)]
    async fn hello_forwarding_rollback_worker(candidate: bool) {
        let (handle, registry, control) = setup();
        if candidate {
            assert_eq!(
                control
                    .handle_control(ConnectionId::new(90), hello("channel-module"))
                    .unwrap()[0]
                    .header
                    .ty,
                FrameType::HelloAck
            );
            handle.open_swap("channel-module", "candidate".into());
        }
        let forwarding = control.forwarding();
        forwarding.begin_daemon_drain().unwrap();
        let role = if candidate {
            SpawnRole::SwapCandidate
        } else {
            SpawnRole::Plain
        };
        let spawn = RegistrationSpawn::new(&handle, "channel-module", role, None);
        spawn.ready();
        let router = Arc::new(crate::Router::with_control_handler(Arc::new(control)));
        let info = subc_transport::ConnectionInfo {
            schema: subc_transport::SCHEMA_VERSION,
            wire_version: None,
            endpoints: Vec::new(),
            key: vec![0x42; 32],
            daemon_id: [0x24; 16],
            pid: std::process::id(),
            daemon_ver: "test".into(),
        };
        router.install_registration_service(crate::server::ServerAuth::new(
            info.key.clone(),
            info.daemon_id,
            "test",
        ));
        let (parent, child) = std::os::unix::net::UnixStream::pair().unwrap();
        child.set_nonblocking(true).unwrap();
        let mut child = tokio::net::UnixStream::from_std(child).unwrap();
        handle.serve_registration(
            parent,
            spawn.clone(),
            std::process::id(),
            Instant::now() + Duration::from_secs(5),
        );
        subc_transport::authenticate_client(&mut child, &info, Duration::from_secs(1))
            .await
            .unwrap();
        subc_transport::write_frame(&mut child, &hello("channel-module"))
            .await
            .unwrap();
        let reply = tokio::time::timeout(
            Duration::from_secs(1),
            subc_transport::read_frame(&mut child),
        )
        .await
        .expect("forwarding refusal must settle the channel HELLO")
        .unwrap();
        if let Some(reply) = reply {
            assert_eq!(reply.header.ty, FrameType::Error);
        }
        assert!(!spawn.registered());
        if candidate {
            assert!(registry.get_candidate("channel-module").unwrap().is_none());
        } else {
            assert!(registry.get_module("channel-module").unwrap().is_none());
        }
        tokio::time::timeout(
            Duration::from_secs(1),
            tokio::task::spawn_blocking(move || spawn.retire()),
        )
        .await
        .expect("retirement after HELLO rollback must return")
        .unwrap();
    }

    /// A module that only hears that its connection ended can't say why it
    /// doesn't start, and neither can the person who reads its log.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn registration_channel_refusal_reaches_the_module_before_its_channel_closes() {
        let (handle, _registry, control) = setup();
        let router = Arc::new(crate::Router::with_control_handler(Arc::new(control)));
        let info = subc_transport::ConnectionInfo {
            schema: subc_transport::SCHEMA_VERSION,
            wire_version: None,
            endpoints: Vec::new(),
            key: vec![0x42; 32],
            daemon_id: [0x24; 16],
            pid: std::process::id(),
            daemon_ver: "test".into(),
        };
        router.install_registration_service(crate::server::ServerAuth::new(
            info.key.clone(),
            info.daemon_id,
            "test",
        ));
        let accepted = hello("channel-module");
        let mut body: serde_json::Value = serde_json::from_slice(&accepted.body).unwrap();
        body["manifest"]["capabilities"] = serde_json::json!({"provides": ["with-hyphen.page/v1"], "requires": [], "must_never_reach": []});
        // The answer and the closing race, so once isn't enough.
        for _ in 0..30 {
            let spawn = RegistrationSpawn::new(&handle, "channel-module", SpawnRole::Plain, None);
            spawn.ready();
            let (parent, child) = std::os::unix::net::UnixStream::pair().unwrap();
            child.set_nonblocking(true).unwrap();
            let mut child = tokio::net::UnixStream::from_std(child).unwrap();
            handle.serve_registration(
                parent,
                spawn.clone(),
                std::process::id(),
                Instant::now() + Duration::from_secs(5),
            );
            subc_transport::authenticate_client(&mut child, &info, Duration::from_secs(5))
                .await
                .unwrap();
            let refused = Frame::build(
                FrameType::Hello,
                accepted.header.flags,
                0,
                0,
                accepted.header.corr,
                serde_json::to_vec(&body).unwrap(),
            )
            .unwrap();
            subc_transport::write_frame(&mut child, &refused)
                .await
                .unwrap();
            let answer = tokio::time::timeout(
                Duration::from_secs(5),
                subc_transport::read_frame(&mut child),
            )
            .await
            .expect("the service must answer or close")
            .unwrap()
            .expect("the refusal was lost");
            assert_eq!(code(&[answer]), "invalid_capability_grammar");
            assert!(!spawn.registered());
            tokio::time::timeout(Duration::from_secs(5), spawn.wait_closed())
                .await
                .expect("a refused launch's channel must close");
        }
    }

    #[test]
    fn registration_channel_wrong_id_consumes_hello() {
        let (handle, registry, control) = setup();
        let _spawn = bound(&handle, 1, SpawnRole::Plain);
        assert_eq!(
            code(
                &control
                    .handle_control(ConnectionId::new(1), hello("another-module"))
                    .unwrap()
            ),
            "registration_channel_module_mismatch"
        );
        assert_eq!(
            code(
                &control
                    .handle_control(ConnectionId::new(1), hello("channel-module"))
                    .unwrap()
            ),
            "registration_channel_hello_repeated"
        );
        assert_eq!(registry.active_registration_count().unwrap(), 0);
    }

    #[test]
    fn registration_channel_second_hello_is_refused() {
        let (handle, registry, control) = setup();
        let _spawn = bound(&handle, 1, SpawnRole::Plain);
        let replies = control
            .handle_control(ConnectionId::new(1), hello("channel-module"))
            .unwrap();
        assert_eq!(
            replies[0].header.ty,
            FrameType::HelloAck,
            "{}",
            String::from_utf8_lossy(&replies[0].body)
        );
        assert_eq!(
            code(
                &control
                    .handle_control(ConnectionId::new(1), hello("channel-module"))
                    .unwrap()
            ),
            "registration_channel_hello_repeated"
        );
        assert_eq!(registry.active_registration_count().unwrap(), 1);
    }

    #[test]
    fn registration_channel_hello_after_exit_is_refused() {
        let (handle, registry, control) = setup();
        let spawn = bound(&handle, 1, SpawnRole::Plain);
        spawn.retire();
        assert_eq!(
            code(
                &control
                    .handle_control(ConnectionId::new(1), hello("channel-module"))
                    .unwrap()
            ),
            "registration_channel_closed"
        );
        assert_eq!(registry.active_registration_count().unwrap(), 0);
    }

    #[test]
    fn registration_channel_plain_respawn_during_swap_preserves_draining_slot() {
        let (handle, registry, control) = setup();
        let _incumbent = bound(&handle, 1, SpawnRole::Plain);
        assert_eq!(
            control
                .handle_control(ConnectionId::new(1), hello("channel-module"))
                .unwrap()[0]
                .header
                .ty,
            FrameType::HelloAck
        );
        handle.open_swap("channel-module", "legacy-swap-token".into());
        let _candidate = bound(&handle, 2, SpawnRole::SwapCandidate);
        assert_eq!(
            control
                .handle_control(ConnectionId::new(2), hello("channel-module"))
                .unwrap()[0]
                .header
                .ty,
            FrameType::HelloAck
        );
        registry
            .promote_candidate("channel-module")
            .unwrap()
            .unwrap();
        control.cleanup_connection(ConnectionId::new(2)).unwrap();
        assert_eq!(
            handle.swap_hello_admission("channel-module", None),
            SwapHelloAdmission::Refused
        );
        let _respawn = bound(&handle, 3, SpawnRole::Plain);
        assert_eq!(
            control
                .handle_control(ConnectionId::new(3), hello("channel-module"))
                .unwrap()[0]
                .header
                .ty,
            FrameType::HelloAck
        );
        assert_eq!(
            registry
                .get_module("channel-module")
                .unwrap()
                .unwrap()
                .connection_id,
            ConnectionId::new(3)
        );
        assert!(registry
            .get_module_by_connection(ConnectionId::new(1))
            .unwrap()
            .is_some());
        assert!(registry.list_modules_with_nonce_verification().unwrap().1[0].1);
        control.cleanup_connection(ConnectionId::new(1)).unwrap();
        assert_eq!(
            registry
                .get_module("channel-module")
                .unwrap()
                .unwrap()
                .connection_id,
            ConnectionId::new(3)
        );
    }

    fn auth() -> (crate::server::ServerAuth, subc_transport::ConnectionInfo) {
        let key = vec![0x42; 32];
        let daemon_id = [0x24; 16];
        let info = subc_transport::ConnectionInfo {
            schema: subc_transport::SCHEMA_VERSION,
            wire_version: None,
            endpoints: Vec::new(),
            key: key.clone(),
            daemon_id,
            pid: std::process::id(),
            daemon_ver: "test".into(),
        };
        (crate::server::ServerAuth::new(key, daemon_id, "test"), info)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn registration_channel_service_reuses_authenticated_frames_and_never_reconnects() {
        let (handle, registry, _) = setup();
        let forwarding = Arc::new(crate::ForwardingTable::default());
        let control = crate::ControlHandler::with_forwarding(registry.clone(), forwarding.clone())
            .with_supervisor(handle.clone());
        let router = Arc::new(crate::Router::with_control_handler(Arc::new(control)));
        let (auth, info) = auth();
        router.install_registration_service(auth);
        let spawn = RegistrationSpawn::new(&handle, "channel-module", SpawnRole::Plain, None);
        spawn.ready();
        let (parent, child) = std::os::unix::net::UnixStream::pair().unwrap();
        child.set_nonblocking(true).unwrap();
        let mut child = tokio::net::UnixStream::from_std(child).unwrap();
        handle.serve_registration(
            parent,
            spawn.clone(),
            std::process::id(),
            Instant::now() + Duration::from_secs(2),
        );
        subc_transport::authenticate_client(&mut child, &info, Duration::from_secs(2))
            .await
            .unwrap();
        let mut body: subc_protocol::ModuleHelloBody =
            serde_json::from_slice(&hello("channel-module").body).unwrap();
        body.control_ops = Some(vec!["health.check".into()]);
        let registration = Frame::build(
            FrameType::Hello,
            super::super::control_flags(),
            0,
            0,
            1,
            serde_json::to_vec(&body).unwrap(),
        )
        .unwrap();
        subc_transport::write_frame(&mut child, &registration)
            .await
            .unwrap();
        assert_eq!(
            subc_transport::read_frame(&mut child)
                .await
                .unwrap()
                .unwrap()
                .header
                .ty,
            FrameType::HelloAck
        );
        assert!(
            registry.list_modules_with_nonce_verification().unwrap().1[0].1,
            "the channel itself proves the spawn identity without a body nonce"
        );
        let ping = Frame::build(
            FrameType::Ping,
            subc_protocol::Flags::new(false, subc_protocol::Priority::Interactive, false),
            0,
            0,
            11,
            Vec::new(),
        )
        .unwrap();
        subc_transport::write_frame(&mut child, &ping)
            .await
            .unwrap();
        assert_eq!(
            subc_transport::read_frame(&mut child)
                .await
                .unwrap()
                .unwrap()
                .header
                .ty,
            FrameType::Pong
        );
        let request = Frame::build(
            FrameType::Request,
            subc_protocol::Flags::new(false, subc_protocol::Priority::Interactive, false),
            0,
            0,
            12,
            serde_json::to_vec(
                &subc_protocol::session::ModuleControlRequestFromModule::CatalogUpdate {
                    provides: Vec::new(),
                    capabilities: None,
                    ready: Some(true),
                },
            )
            .unwrap(),
        )
        .unwrap();
        subc_transport::write_frame(&mut child, &request)
            .await
            .unwrap();
        assert_eq!(
            subc_transport::read_frame(&mut child)
                .await
                .unwrap()
                .unwrap()
                .header
                .ty,
            FrameType::Response
        );
        let started = tokio::time::Instant::now();
        let pending = forwarding
            .begin_health_probe_rpc_for(
                "channel-module",
                "health.check",
                started,
                started + Duration::from_secs(2),
            )
            .unwrap();
        let health = Frame::build(
            FrameType::Request,
            super::super::control_flags(),
            0,
            0,
            pending.corr,
            serde_json::to_vec(&subc_protocol::session::ModuleControlRequest::HealthCheck {})
                .unwrap(),
        )
        .unwrap();
        pending.module_sink.send(health).await.unwrap();
        let health = tokio::time::timeout(
            Duration::from_secs(2),
            subc_transport::read_frame(&mut child),
        )
        .await
        .unwrap()
        .unwrap()
        .unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&health.body).unwrap(),
            json!({"op":"health.check"})
        );
        let reply =
            json!({"op":"health.check", "status":"degraded", "detail":"channel health reply"});
        let response = Frame::build(
            FrameType::Response,
            super::super::control_flags(),
            0,
            0,
            health.header.corr,
            serde_json::to_vec(&reply).unwrap(),
        )
        .unwrap();
        subc_transport::write_frame(&mut child, &response)
            .await
            .unwrap();
        match tokio::time::timeout(Duration::from_secs(2), pending.receiver)
            .await
            .unwrap()
            .unwrap()
        {
            crate::forwarding::ModuleControlRpcOutcome::Health(response, None) => {
                assert_eq!(serde_json::to_value(response).unwrap(), reply)
            }
            other => panic!("health reply did not traverse the channel: {other:?}"),
        }
        let push_body =
            serde_json::to_vec(&subc_protocol::config::ConfigChanged::new(7, Vec::new())).unwrap();
        let push = Frame::build(
            FrameType::Push,
            super::super::control_flags(),
            0,
            0,
            0,
            push_body.clone(),
        )
        .unwrap();
        pending.module_sink.send(push).await.unwrap();
        let pushed = tokio::time::timeout(
            Duration::from_secs(2),
            subc_transport::read_frame(&mut child),
        )
        .await
        .unwrap()
        .unwrap()
        .unwrap();
        assert_eq!(pushed.header.ty, FrameType::Push);
        assert_eq!(pushed.body, push_body);
        drop(pending.module_sink);
        spawn.retire();
        assert!(tokio::time::timeout(
            Duration::from_secs(2),
            subc_transport::read_frame(&mut child)
        )
        .await
        .unwrap()
        .unwrap()
        .is_none());
        tokio::time::timeout(Duration::from_secs(2), async {
            while registry.get_module("channel-module").unwrap().is_some() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn early_channel_eof_does_not_release_a_legacy_nonce_hello() {
        use std::{future::Future, task::Poll};

        let (handle, _, _) = setup();
        let spawn = RegistrationSpawn::new(&handle, "channel-module", SpawnRole::Plain, None);
        spawn.retire_registration_channel();
        spawn.wait_closed().await;

        let launch = spawn.wait_launch();
        tokio::pin!(launch);
        std::future::poll_fn(|cx| {
            assert!(launch.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
        spawn.ready();
        launch.await;
        assert_eq!(spawn.check(), Err(REGISTRATION_CHANNEL_CLOSED));
        assert!(spawn.authority.alive());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn registration_channel_missing_or_gone_service_closes_without_nonce_fallback() {
        let (handle, _, control) = setup();
        for installed in [false, true] {
            if installed {
                let router = Arc::new(crate::Router::with_control_handler(Arc::new(
                    control.clone(),
                )));
                router.install_registration_service(auth().0);
                drop(router);
            }
            let spawn = RegistrationSpawn::new(&handle, "channel-module", SpawnRole::Plain, None);
            let (parent, child) = std::os::unix::net::UnixStream::pair().unwrap();
            child.set_nonblocking(true).unwrap();
            let mut child = tokio::net::UnixStream::from_std(child).unwrap();
            handle.serve_registration(
                parent,
                spawn.clone(),
                1,
                Instant::now() + Duration::from_secs(1),
            );
            use tokio::io::AsyncReadExt;
            assert_eq!(child.read(&mut [0]).await.unwrap(), 0);
            assert_eq!(spawn.check(), Err("registration_channel_closed"));
            assert!(handle.spawn_nonce("channel-module").is_none());
        }
    }

    #[test]
    fn registration_channel_service_installs_only_once() {
        let (handle, _, control) = setup();
        let router = Arc::new(crate::Router::with_control_handler(Arc::new(control)));
        router.install_registration_service(auth().0);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            router.install_registration_service(auth().0)
        }));
        assert_eq!(result.is_err(), cfg!(debug_assertions));
        assert!(handle
            .registration_service
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_some());
    }

    #[cfg(target_os = "macos")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn registration_channel_macos_hello_waits_for_verified_transition_and_refusal_closes() {
        for refused in [false, true] {
            let (handle, _, control) = setup();
            let router = Arc::new(crate::Router::with_control_handler(Arc::new(control)));
            let (auth, info) = auth();
            router.install_registration_service(auth);
            let roster = ChildRoster::default();
            roster.set_privacy_trampoline(Ok(test_privacy_trampoline()));
            let scratch = cortexkit_test_support::ScratchDir::new("channel-launch");
            let spec = ModuleSpec {
                script: None,
                module_id: "channel-module".into(),
                program: "/bin/sleep".into(),
                args: vec!["60".into()],
                env: [
                    "HOME",
                    "XDG_DATA_HOME",
                    "XDG_RUNTIME_DIR",
                    "XDG_CONFIG_HOME",
                ]
                .into_iter()
                .map(|key| (key.into(), scratch.display().to_string()))
                .collect(),
                reserved: false,
                reserved_prefixes: Vec::new(),
                protocol: ModuleProtocol::Subc,
                overlap: Default::default(),
                carry_containment: false,
            };
            let mut spec = spec;
            spec.protocol = ModuleProtocol::None;
            let owner = super::super::suspended_spawn_tests::gated_owner(&scratch, &spec, true);
            let mut runtime =
                Supervisor::new_for_test(Arc::new(Registry::default()), RestartPolicy::default())
                    .with_config_runtime(owner)
                    .runtime_config();
            runtime.child_roster = roster;
            let mut child = spawn_child_in_slot_async(&spec, &runtime, SpawnRole::Plain, false)
                .await
                .unwrap();
            let spawn = RegistrationSpawn::new(&handle, "channel-module", SpawnRole::Plain, None);
            child.registration_spawn = Some(spawn.clone());
            let (parent, peer) = std::os::unix::net::UnixStream::pair().unwrap();
            peer.set_nonblocking(true).unwrap();
            let mut peer = tokio::net::UnixStream::from_std(peer).unwrap();
            handle.serve_registration(
                parent,
                spawn,
                child.pid,
                Instant::now() + Duration::from_secs(2),
            );
            subc_transport::authenticate_client(&mut peer, &info, Duration::from_secs(2))
                .await
                .unwrap();
            subc_transport::write_frame(&mut peer, &hello("channel-module"))
                .await
                .unwrap();
            let pid = child.pid;
            tokio::time::timeout(Duration::from_secs(2), async {
                while !subc_os::privacy_identity::SuspendedSignature::is_suspended(pid).unwrap() {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            })
            .await
            .unwrap();
            // The exec-acknowledgement reader returns EOF and the PID has not changed. Neither fact
            // authorizes HELLO before signature verification and resume.
            let reader = &child.privacy_exec.as_ref().unwrap().reader;
            let mut readiness = reader.readable().await.unwrap();
            assert_eq!(
                readiness
                    .try_io(|reader| {
                        use std::io::Read;
                        reader.get_ref().read(&mut [0])
                    })
                    .unwrap()
                    .unwrap(),
                0
            );
            assert_eq!(child.pid, pid);
            assert!(tokio::time::timeout(
                Duration::from_millis(50),
                subc_transport::read_frame(&mut peer)
            )
            .await
            .is_err());
            if refused {
                child.privacy_exec.as_mut().unwrap().expected = None;
            }
            child.confirm_privacy_exec().await;
            let reply = tokio::time::timeout(
                Duration::from_secs(2),
                subc_transport::read_frame(&mut peer),
            )
            .await
            .unwrap()
            .unwrap();
            if refused {
                assert!(reply.is_none());
            } else {
                assert_eq!(reply.unwrap().header.ty, FrameType::HelloAck);
            }
            let _ = child.start_admission_kill();
            child.wait().await.unwrap();
        }
    }
}

pub(crate) const DEFAULT_REGISTER_TIMEOUT: Duration = Duration::from_secs(120);
pub(super) const REGISTRY_RELEASE_TIMEOUT: Duration = Duration::from_secs(1);
pub(super) const REGISTRY_RELEASE_POLL: Duration = Duration::from_millis(10);

impl SupervisedChild {
    pub(super) fn retire_registration(&self) {
        // All exit observers enter here before cleanup can await. The retired
        // program-binding flag and the registration's Dead state make repeated
        // observations harmless, even when another task observes the group
        // leader retained unreaped to reserve its process-group id.
        if let Some(spawn) = &self.registration_spawn {
            spawn.retire();
        } else if let Some(binding) = &self._program_binding {
            binding.retire();
        }
        #[cfg(unix)]
        if let Some(channel) = &self.registration_channel {
            let _ = channel.shutdown(std::net::Shutdown::Both);
        }
        #[cfg(windows)]
        if let Some(channel) = &self.registration_channel {
            if let Ok(shutdown) = channel.shutdown_handle() {
                shutdown.shutdown();
            }
        }
    }
    pub(super) fn registered_since_spawn(&self) -> bool {
        self.registration_watch
            .as_ref()
            .is_some_and(|watch| *watch.changes.borrow() != watch.baseline)
    }

    pub(super) fn awaiting_registration(&self) -> bool {
        // Admission failure retires the channel before its kill becomes
        // waitable. That closure must not replace the admission failure with
        // a registration failure and spend crash restart budget.
        let admission_failed = self.admission_kill_sent && self.spawn_failure.is_some();
        !admission_failed && !self.registered_since_spawn()
    }
}

fn registration_release_events() -> &'static watch::Sender<u64> {
    static EVENTS: OnceLock<watch::Sender<u64>> = OnceLock::new();
    EVENTS.get_or_init(|| {
        let (sender, _receiver) = watch::channel(0);
        sender
    })
}

pub(crate) fn notify_registration_release() {
    let events = registration_release_events();
    let next_generation = (*events.borrow()).wrapping_add(1);
    events.send_replace(next_generation);
}

#[cfg(test)]
#[derive(Debug)]
pub(super) struct IdentitySamplePause {
    pub(super) reached: std::sync::mpsc::Sender<()>,
    pub(super) release: std::sync::mpsc::Receiver<()>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ReservedHelloRejection {
    Exact {
        module_id: String,
    },
    Prefix {
        prefix: String,
        owner_module_id: String,
    },
}

/// Identity facts established by the reserved-module policy for one HELLO.
#[derive(Debug, Default)]
pub(crate) struct ReservedHelloVerification {
    pub(crate) nonce_verified: bool,
    pub(crate) prefix_owner: Option<String>,
}

fn matching_reserved_prefix<'a>(
    owners: &'a HashMap<String, String>,
    module_id: &str,
) -> Option<(&'a String, &'a String)> {
    owners
        .iter()
        .filter(|(prefix, _)| module_id.starts_with(prefix.as_str()))
        .max_by_key(|(prefix, _)| prefix.len())
}

impl SupervisorHandle {
    /// Record the launch nonce from a supervised spawn, replacing any prior nonce so
    /// a respawn invalidates stale consumer identities.
    pub fn set_spawn_nonce(&self, module_id: &str, nonce: String) {
        self.spawn_nonces
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(module_id.to_string(), nonce);
        self.refresh_program_binding_nonces(module_id);
    }

    /// Record the launch nonce expected from the next HELLO for a reserved module,
    /// replacing any prior nonce (a respawn invalidates the previous one).
    pub fn set_reserved_nonce(&self, module_id: &str, nonce: String) {
        {
            let mut reserved = self
                .reserved_nonces
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            self.implicit_protocol_none
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .remove(module_id);
            reserved.insert(module_id.to_string(), Some(nonce));
        }
        self.refresh_program_binding_nonces(module_id);
    }

    /// Record namespace prefixes owned by a supervised module.
    pub fn set_reserved_prefixes(&self, owner_module_id: &str, prefixes: &[String]) {
        let mut owners = self
            .reserved_prefix_owners
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        owners.retain(|_, owner| owner != owner_module_id);
        for prefix in prefixes {
            owners.insert(prefix.clone(), owner_module_id.to_string());
        }
    }

    pub(crate) fn remove_reserved_prefix_children(&self, module_ids: &mut BTreeSet<String>) {
        let owners = self
            .reserved_prefix_owners
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        module_ids.retain(|id| {
            matching_reserved_prefix(&owners, id).is_none_or(|(_, owner)| owner == id)
        });
    }

    /// The launch nonce most recently minted for a module's spawn, if any.
    pub(crate) fn spawn_nonce(&self, module_id: &str) -> Option<String> {
        if self.module_is_gated(module_id) {
            return None;
        }
        self.spawn_nonces
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(module_id)
            .cloned()
    }

    #[cfg(all(test, unix))]
    pub(crate) fn legacy_nonce_present_for_test(&self, module: &str) -> bool {
        self.spawn_nonces.lock().unwrap().contains_key(module)
    }

    pub(crate) fn apply_identity_configuration(&self, spec: &ModuleSpec) {
        // Prefix ownership follows staged configuration, not the running
        // child's launch settings. A respawn may still carry an older spec.
        self.set_reserved_prefixes(&spec.module_id, &spec.reserved_prefixes);
        let protocol = self
            .get(&spec.module_id)
            .and_then(|module| {
                let snapshot = module.inner.snapshot.lock().ok()?;
                snapshot
                    .process_alive
                    .then_some(snapshot.spawned_protocol.unwrap_or(spec.protocol))
            })
            .unwrap_or(spec.protocol);
        self.apply_identity_policy(spec, protocol);
    }

    #[cfg(all(test, unix))]
    pub(crate) fn pause_plain_identity_policy_for_test(
        &self,
        module: &str,
    ) -> (std::sync::mpsc::Receiver<()>, std::sync::mpsc::Sender<()>) {
        let (reached, waiting) = std::sync::mpsc::channel();
        let (release, paused) = std::sync::mpsc::channel();
        *self.plain_identity_policy_pause.lock().unwrap() = Some((
            module.to_owned(),
            IdentitySamplePause {
                reached,
                release: paused,
            },
        ));
        (waiting, release)
    }

    pub(super) fn apply_identity_policy(&self, spec: &ModuleSpec, protocol: ModuleProtocol) {
        let channel_only = self.module_is_gated(&spec.module_id);
        let mut current_nonces = self
            .spawn_nonces
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if protocol == ModuleProtocol::None || channel_only {
            current_nonces.remove(&spec.module_id);
        }
        let spawn_nonce = current_nonces.get(&spec.module_id).cloned();
        #[cfg(test)]
        if let Some(pause) = self.identity_sample_pause.lock().unwrap().take() {
            pause.reached.send(()).unwrap();
            pause.release.recv().unwrap();
        }
        let mut reserved_nonces = self
            .reserved_nonces
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut implicit = self
            .implicit_protocol_none
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if spec.reserved {
            implicit.remove(&spec.module_id);
        } else if protocol == ModuleProtocol::None {
            if !reserved_nonces.contains_key(&spec.module_id) {
                implicit.insert(spec.module_id.clone());
            }
        } else if implicit.remove(&spec.module_id) {
            reserved_nonces.remove(&spec.module_id);
        }
        if spec.reserved || protocol == ModuleProtocol::None {
            // `None` (no spawn nonce minted) is INSERTED, not skipped: a
            // reserved name whose module has never spawned has no legitimate
            // holder, and the entry's absence is what used to leave the name
            // open to the first claimant.
            reserved_nonces.insert(spec.module_id.clone(), spawn_nonce);
        }
        drop(implicit);
        drop(reserved_nonces);
        drop(current_nonces);
        self.refresh_program_binding_nonces(&spec.module_id);
        // A later unreserved declaration must not silently unreserve an id that
        // was retained after its reserved configuration was removed. The explicit
        // release ceremony is the only operation that retires that gate.
        self.removal_tombstones
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&spec.module_id);
    }

    /// Whether a HELLO claiming `module_id` is authorized. An exact reserved id is
    /// authorized only by its expected nonce; otherwise a matching reserved prefix
    /// is authorized by the owner module's current spawn nonce. Non-reserved ids
    /// with no matching prefix are always authorized.
    pub fn reserved_hello_authorized(&self, module_id: &str, presented: Option<&str>) -> bool {
        self.reserved_hello_verification(module_id, presented)
            .is_ok()
    }

    /// Whether HELLO passed a nonce check that was actually required by reserved
    /// module policy, or the refusal explaining why a required check failed.
    pub(crate) fn reserved_hello_verification(
        &self,
        module_id: &str,
        presented: Option<&str>,
    ) -> Result<ReservedHelloVerification, ReservedHelloRejection> {
        if self.module_is_gated(module_id) {
            return Err(ReservedHelloRejection::Exact {
                module_id: module_id.into(),
            });
        }
        self.hello_verification(module_id, presented, false)
    }

    pub(crate) fn channel_hello_verification(
        &self,
        module_id: &str,
    ) -> Result<ReservedHelloVerification, ReservedHelloRejection> {
        if self
            .get(module_id)
            .is_some_and(|module| module.declared_protocol().ok() == Some(ModuleProtocol::None))
        {
            return Err(ReservedHelloRejection::Exact {
                module_id: module_id.into(),
            });
        }
        let mut verification = self.hello_verification(module_id, None, true)?;
        verification.nonce_verified = true;
        Ok(verification)
    }

    pub(crate) fn prefix_claim_authorized(&self, owner: &str, module_id: &str) -> bool {
        self.prefix_claim_publication(owner, module_id).is_some()
    }

    #[cfg(all(test, unix))]
    pub(crate) fn prefix_publication_locked_for_test(&self) -> bool {
        matches!(
            self.reserved_prefix_owners.try_lock(),
            Err(std::sync::TryLockError::WouldBlock)
        )
    }

    // Keep this guard through registry/forwarding publication. Rescans replace
    // prefix owners without stopping their launches, so the spawn guard alone
    // cannot fence a reservation transfer.
    pub(crate) fn prefix_claim_publication(
        &self,
        owner: &str,
        module_id: &str,
    ) -> Option<std::sync::MutexGuard<'_, HashMap<String, String>>> {
        if subc_protocol::manifest::validate_module_id(module_id).is_err()
            || self.module_is_gated(module_id)
            || self
                .reserved_nonces
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .contains_key(module_id)
        {
            return None;
        }
        let owners = self
            .reserved_prefix_owners
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let authorized = matching_reserved_prefix(&owners, module_id)
            .is_some_and(|(prefix, holder)| holder == owner && module_id.len() > prefix.len());
        authorized.then_some(owners)
    }

    fn hello_verification(
        &self,
        module_id: &str,
        presented: Option<&str>,
        channel: bool,
    ) -> Result<ReservedHelloVerification, ReservedHelloRejection> {
        let nonces = self
            .reserved_nonces
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(expected) = nonces.get(module_id) {
            // `None` = reserved with no legitimate holder: refuse every
            // presentation, because no process can hold a nonce that was never
            // minted. Only a real minted nonce admits, in constant time.
            let authorized = channel
                || match expected {
                    Some(expected) => presented.is_some_and(|p| {
                        !p.is_empty() && constant_time_eq(expected.as_bytes(), p.as_bytes())
                    }),
                    None => false,
                };
            if authorized {
                return Ok(ReservedHelloVerification {
                    nonce_verified: true,
                    prefix_owner: None,
                });
            }
            return Err(ReservedHelloRejection::Exact {
                module_id: module_id.to_string(),
            });
        }
        drop(nonces);

        let matched_prefix = {
            let owners = self
                .reserved_prefix_owners
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            matching_reserved_prefix(&owners, module_id)
                .map(|(prefix, owner)| (prefix.clone(), owner.clone()))
        };
        let Some((prefix, owner_module_id)) = matched_prefix else {
            return Ok(ReservedHelloVerification::default());
        };

        if module_id.len() == prefix.len()
            || (!channel
                && (self.module_is_gated(&owner_module_id) || self.protocol_none(&owner_module_id)))
        {
            return Err(ReservedHelloRejection::Prefix {
                prefix,
                owner_module_id,
            });
        }

        let authorized = if channel {
            owner_module_id == module_id
        } else {
            presented.is_some_and(|presented| {
                self.spawn_nonces
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .get(&owner_module_id)
                .is_some_and(|expected| !presented.is_empty() && constant_time_eq(expected.as_bytes(), presented.as_bytes()))
                // While the owner is being swapped, children started by
                // either of its two processes hold that process's nonce.
                || self.swap_nonce_matches(&owner_module_id, presented)
            })
        };
        if authorized {
            Ok(ReservedHelloVerification {
                nonce_verified: true,
                prefix_owner: (owner_module_id != module_id).then_some(owner_module_id),
            })
        } else {
            Err(ReservedHelloRejection::Prefix {
                prefix,
                owner_module_id,
            })
        }
    }

    /// Whether a consumer connection proved it came from a daemon-spawned module.
    ///
    /// Absence of an expected spawn nonce is a hard failure: consumer_identity is
    /// accepted only for module ids the supervisor has spawned.
    pub fn spawned_consumer_authorized(&self, module_id: &str, presented: &str) -> bool {
        if self.module_is_gated(module_id) || self.protocol_none(module_id) {
            return false;
        }
        let nonces = self
            .spawn_nonces
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let current = nonces.get(module_id).is_some_and(|expected| {
            !presented.is_empty() && constant_time_eq(expected.as_bytes(), presented.as_bytes())
        });
        drop(nonces);
        // Before cutover both launches may attest. Promotion removes the
        // incumbent's token even if its process still needs time to drain.
        current || self.swap_nonce_matches(module_id, presented)
    }
}

impl SupervisorHandle {
    pub(super) fn protocol_none(&self, module: &str) -> bool {
        self.get(module)
            .is_some_and(|module| module.declared_protocol().ok() == Some(ModuleProtocol::None))
    }
}

impl SupervisorHandle {
    /// Test/support lookup for the current launch nonce of a supervised spawn.
    pub fn spawn_launch_nonce_for(&self, module_id: &str) -> Option<String> {
        self.spawn_nonce(module_id)
    }

    /// Test/support lookup for the HELLO-gating nonce of a reserved module.
    pub fn reserved_launch_nonce_for(&self, module_id: &str) -> Option<String> {
        if self.module_is_gated(module_id) {
            return None;
        }
        self.reserved_nonces
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(module_id)
            .cloned()
            .flatten()
    }
}

/// Constant-time byte comparison so a reserved-nonce mismatch leaks no timing
/// signal about how many leading bytes matched.
pub(super) fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

pub(super) struct RegistrationWatch {
    pub(super) changes: watch::Receiver<u64>,
    pub(super) baseline: u64,
}

// Capture before spawning: a fast child's accepted HELLO can disappear from the
// active registry before the monitor first runs. A pre-existing registration
// must not satisfy a new process's deadline either.
pub(super) fn watch_registration(
    registry: &Registry,
    spec: &ModuleSpec,
) -> Option<RegistrationWatch> {
    if spec.protocol != ModuleProtocol::Subc {
        return None;
    }
    let changes = registry.subscribe_module_changes(&spec.module_id).ok()?;
    let baseline = *changes.borrow();
    Some(RegistrationWatch { changes, baseline })
}

pub(super) fn arm_registration_deadline(
    child: &mut SupervisedChild,
    budget: Duration,
    registration_watch: Option<RegistrationWatch>,
) {
    child.registration_watch = registration_watch;
    child.registration_deadline = (child.protocol == ModuleProtocol::Subc
        && child.awaiting_registration())
    .then_some(child.spawned_at + budget);
}

pub(super) enum RegistrationWaitOutcome {
    Registered,
    Exited(ExitReport),
    TimedOut,
}

pub(super) struct ReloadRegistrationFailure {
    pub(super) cleanup_detail: Option<String>,
    pub(super) exit_report: ExitReport,
    pub(super) reason: String,
}

/// Wait for the freshly spawned child to take the ACTIVE slot for `module_id`,
/// the only slot a plain (non-swap) spawn can register into.
pub(super) async fn wait_for_registration_after_reload(
    registry: &Registry,
    module_id: &str,
    snapshot: &SharedSnapshot,
    child: &mut SupervisedChild,
    wait: Duration,
) -> Result<RegistrationWaitOutcome, SuperviseError> {
    wait_for_slot_registration(
        registry,
        crate::registry::RegistrationSlot::Active(module_id),
        module_id,
        snapshot,
        child,
        wait,
    )
    .await
}

/// Wait for `child` to register into `slot`, or to exit, or for `wait` to pass.
///
/// Keyed on the slot rather than the bare module id because during a swap the
/// id's active slot is already held by the incumbent: an id-keyed wait would
/// report the incumbent's registration as the candidate's and a candidate that
/// never registers would look registered. A swap candidate waits on
/// `crate::registry::RegistrationSlot::Candidate`.
async fn wait_for_slot_registration(
    registry: &Registry,
    slot: crate::registry::RegistrationSlot<'_>,
    module_id: &str,
    snapshot: &SharedSnapshot,
    child: &mut SupervisedChild,
    wait: Duration,
) -> Result<RegistrationWaitOutcome, SuperviseError> {
    let deadline = Instant::now() + wait;
    loop {
        if registry
            .registration(slot)
            .map_err(SuperviseError::Registry)?
            .is_some()
        {
            return Ok(RegistrationWaitOutcome::Registered);
        }

        let now = Instant::now();
        if now >= deadline {
            return Ok(RegistrationWaitOutcome::TimedOut);
        }
        let remaining = deadline.saturating_duration_since(now);
        let poll = remaining.min(REGISTRY_RELEASE_POLL);

        tokio::select! {
            wait_result = child.wait() => {
                let status = wait_result.map_err(|source| SuperviseError::Wait {
                    module_id: module_id.to_string(),
                    source,
                })?;
                return Ok(RegistrationWaitOutcome::Exited(classify_reaped_child_exit(
                    snapshot,
                    child,
                    &status,
                )));
            }
            _ = sleep(poll) => {}
        }
    }
}

pub(super) fn registration_failure_exit_report(mut exit_report: ExitReport) -> ExitReport {
    // A process stopped for missing its first HELLO did not provide service,
    // even if its TERM handler exits zero. Reload also uses this classification
    // when a replacement exits before registering.
    if exit_report.kind != ExitKind::DeliberateSeverance {
        exit_report.kind = ExitKind::Crash;
    }
    exit_report
}

pub(super) async fn handle_reload_child_registration_failure(
    spec: &ModuleSpec,
    runtime: &SupervisorRuntimeConfig,
    registry: &Registry,
    process_liveness: &SupervisorProcessLiveness,
    snapshot: &SharedSnapshot,
    _child: &mut Option<SupervisedChild>,
    failure: ReloadRegistrationFailure,
) -> Result<(), SuperviseError> {
    let ReloadRegistrationFailure {
        exit_report,
        reason,
        cleanup_detail,
    } = failure;
    match on_child_exit_with_detail(
        spec,
        runtime.restart_policy,
        registry,
        snapshot,
        &runtime.terminal_ring,
        &runtime.spawn_events,
        &runtime.child_roster,
        exit_report,
        runtime.recovery_is_daemon,
        cleanup_detail,
    )
    .await
    {
        NextAction::Stop {
            registration_released,
        } => {
            if registration_released {
                process_liveness.untrack_if_current(&spec.module_id, snapshot);
            }
        }
        NextAction::Restart { schedule } => {
            let delay = schedule.map_or(runtime.restart_policy.delay_for_restart(0), |schedule| {
                schedule.delay
            });
            if let Some(schedule) = schedule {
                log_crash_respawn(&spec.module_id, schedule);
            }
            schedule_respawn(
                runtime,
                snapshot,
                &spec.module_id,
                delay,
                RespawnKind::after_exit(schedule),
                true,
                None,
            )?;
        }
    }
    Err(SuperviseError::ReloadFailed {
        module_id: spec.module_id.clone(),
        reason,
    })
}

pub(super) async fn handle_reload_spawn_failure(
    spec: &ModuleSpec,
    runtime: &SupervisorRuntimeConfig,
    process_liveness: &SupervisorProcessLiveness,
    snapshot: &SharedSnapshot,
    _child: &mut Option<SupervisedChild>,
    reason: String,
) -> Result<(), SuperviseError> {
    let now = Instant::now();
    let mut schedule = None;
    update_snapshot(snapshot, Some(&spec.module_id), |state| {
        clear_current_process_facts(state);
        if state.enabled {
            schedule = state.next_crash_restart(&runtime.restart_policy, now);
            state.state = if schedule.is_some() {
                ModuleState::Restarting
            } else {
                if runtime
                    .failure_context(runtime.recovery_is_daemon)
                    .may_retry()
                {
                    state.failed_retry.schedule(&spec.module_id);
                }
                ModuleState::Failed
            };
        } else {
            state.state = ModuleState::Disabled;
        }
    })?;
    if let Some(schedule) = schedule {
        schedule_respawn(
            runtime,
            snapshot,
            &spec.module_id,
            schedule.delay,
            RespawnKind::CrashRestart,
            true,
            None,
        )?;
    } else {
        process_liveness.untrack_if_current(&spec.module_id, snapshot);
    }
    Err(SuperviseError::ReloadFailed {
        module_id: spec.module_id.clone(),
        reason,
    })
}

/// Release a reaped child's registration before allowing another spawn.
///
/// EOF is not a process-lifetime signal: an inherited socket can stay open
/// indefinitely, and serial frame dispatch can be waiting on egress instead of
/// reading EOF. After the normal release grace, request connection close (which
/// cancels both reads and dispatch), then allow one more release grace for the
/// connection guard's forwarding cleanup. Never evict a different connection.
pub(super) async fn release_dead_registration(
    registry: &Registry,
    forwarding: Option<&ForwardingTable>,
    snapshot: &SharedSnapshot,
    module_id: &str,
    failure: &FailureContext,
) -> Result<(), SuperviseError> {
    let result = async {
        let registration = registry
            .get_module(module_id)
            .map_err(SuperviseError::Registry)?;
        match wait_for_registration_release(registry, module_id, REGISTRY_RELEASE_TIMEOUT).await {
            Ok(()) => return Ok(()),
            Err(SuperviseError::RegistrationStillActive { .. }) => {}
            Err(err) => return Err(err),
        }
        let pid = lock_snapshot(snapshot)?.reaped_pid;
        if let (Some(registration), Some(forwarding), Some(pid)) = (registration, forwarding, pid) {
            warn!(
                module_id,
                pid,
                connection_id = registration.connection_id.get(),
                "reaped module registration outlived release grace; closing dead connection"
            );
            forwarding.request_connection_close(
                registration.connection_id,
                CloseReason::new(
                    "supervised_process_reaped",
                    format!("module '{module_id}' pid {pid} exited"),
                ),
            );
            wait_for_slot_registration_release(
                registry,
                crate::registry::RegistrationSlot::Connection(registration.connection_id),
                REGISTRY_RELEASE_TIMEOUT,
            )
            .await?;
        }
        wait_for_registration_release(registry, module_id, Duration::ZERO).await
    }
    .await;
    if let Err(err) = &result {
        fail_snapshot(snapshot, Some(module_id), None, failure);
        error!(module_id, error = %err, "registration release failed after child exit; module is failed and start can retry");
    }
    result
}

/// Wait for the ACTIVE registration of `module_id` to go away, which is what a
/// plain stop or restart waits for before it spawns a replacement.
pub(super) async fn wait_for_registration_release(
    registry: &Registry,
    module_id: &str,
    wait: Duration,
) -> Result<(), SuperviseError> {
    wait_for_slot_registration_release(
        registry,
        crate::registry::RegistrationSlot::Active(module_id),
        wait,
    )
    .await
}

/// Wait for the registration in `slot` to go away.
///
/// Keyed on the slot rather than the bare module id because a successful swap
/// never empties the id's active slot (the promoted candidate is in it), so an
/// id-keyed wait for the incumbent's release would always time out. Draining a
/// swap's incumbent waits on `crate::registry::RegistrationSlot::Connection` with the
/// incumbent's connection instead.
pub(super) async fn wait_for_slot_registration_release(
    registry: &Registry,
    slot: crate::registry::RegistrationSlot<'_>,
    wait: Duration,
) -> Result<(), SuperviseError> {
    let deadline = Instant::now() + wait;
    let mut release_events = registration_release_events().subscribe();
    let still_active = |registration: &crate::registry::ModuleRegistration| {
        SuperviseError::RegistrationStillActive {
            module_id: registration.manifest.module_id.clone(),
            waited: wait,
        }
    };
    loop {
        let _observed_generation = *release_events.borrow_and_update();
        let Some(registration) = registry
            .registration(slot)
            .map_err(SuperviseError::Registry)?
        else {
            return Ok(());
        };

        let now = Instant::now();
        if now >= deadline {
            return Err(still_active(&registration));
        }

        let remaining = deadline.saturating_duration_since(now);
        match timeout(remaining, release_events.changed()).await {
            Ok(Ok(())) | Ok(Err(_)) => {}
            Err(_) => return Err(still_active(&registration)),
        }
    }
}

pub(super) fn registration_child_is_running(child: &mut SupervisedChild) -> bool {
    child.try_wait().is_ok_and(|status| status.is_none())
}
