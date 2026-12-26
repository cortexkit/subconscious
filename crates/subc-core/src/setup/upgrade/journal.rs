use super::*;
use crate::setup::install_journal::{
    activation::{self, Control, Intent},
    files,
    system::SystemRecovery,
    Build, Live,
};

pub(in crate::setup) fn stop_module_and_wait(
    control: &mut impl Control,
    module: &str,
    timeout: Duration,
) -> Result<(), String> {
    let deadline = Instant::now() + timeout;
    control.stop(Some(module))?;
    loop {
        if control.same_process(Some(module), None)?
            && control.intent(Some(module))? == Some(Intent::Module { enabled: false })
        {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "{module} did not stop within {} seconds",
                timeout.as_secs()
            ));
        }
        thread::sleep(Duration::from_millis(100));
    }
}

#[derive(Debug)]
pub(super) struct RollbackPrompt {
    snapshot: crate::setup::prompt::PromptSnapshot,
    prior: Value,
    runtime: Result<super::super::runtime::RuntimeStatus, String>,
    paths: super::super::runtime::RuntimePaths,
    live: BTreeMap<String, Result<Option<Live>, String>>,
}

impl SystemUpgradeBackend {
    pub(super) fn pause_app_rollback(&mut self) -> Result<(), String> {
        if self.app_hold.is_none() {
            return Ok(());
        }
        let paths = self.runtime_paths()?;
        self.pause_app_rollback_at(paths)
    }

    fn pause_app_rollback_at(
        &mut self,
        paths: super::super::runtime::RuntimePaths,
    ) -> Result<(), String> {
        let platform = super::super::runtime::RuntimePlatform::current();
        let snapshot = crate::setup::prompt::PromptSnapshot::capture(
            self.inventory.manifest(),
            self.targets
                .values()
                .map(|entry| entry.destination.clone())
                .chain([self.config_path.clone(), paths.definition.clone()]),
        )?;
        let runtime = self.observe_rollback_runtime(platform);
        let live = self.rollback_activation_observations(&paths);
        let prior = self
            .inventory
            .suspend_transaction()
            .ok_or("refusal: no journaled upgrade is available to roll back")?;
        self.rollback_prompt = Some(RollbackPrompt {
            snapshot,
            prior,
            runtime,
            paths,
            live,
        });
        self.inventory.release_lock();
        self.app_hold.take();
        Ok(())
    }

    pub(super) fn resume_app_rollback(&mut self, decision: RollbackDecision) -> Result<(), String> {
        let Some(prompt) = self.rollback_prompt.take() else {
            return Ok(());
        };
        let hold = super::super::install_lock::InstallHold::take(
            self.inventory.manifest(),
            "ck upgrade (app)",
            super::super::install_lock::WAIT,
        )?;
        prompt.snapshot.check()?;
        if decision == RollbackDecision::Accepted {
            self.check_rollback_liveness(&prompt)?;
        }
        self.inventory.resume_transaction(prompt.prior)?;
        self.app_hold = Some(hold);
        Ok(())
    }

    fn check_rollback_liveness(&mut self, prompt: &RollbackPrompt) -> Result<(), String> {
        let platform = super::super::runtime::RuntimePlatform::current();
        let runtime = self.observe_rollback_runtime(platform)?;
        let before = prompt.runtime.as_ref().map_err(|error| format!("refusal: could not read daemon service state before rollback confirmation: {error}; rerun ck upgrade"))?;
        if runtime.live != before.live || runtime.registered != before.registered {
            return Err("refusal: the daemon service state changed while waiting for rollback confirmation; rerun ck upgrade".into());
        }
        let current = self.rollback_activation_observations(&prompt.paths);
        let changed: Vec<_> = prompt
            .live
            .iter()
            .filter_map(|(name, old)| (current.get(name) != Some(old)).then_some(name.as_str()))
            .collect();
        if !changed.is_empty() {
            return Err(format!("refusal: the running identity or build of {} changed while waiting for confirmation; rerun ck upgrade", changed.join(", ")));
        }
        Ok(())
    }

    fn observe_rollback_runtime(
        &mut self,
        platform: super::super::runtime::RuntimePlatform,
    ) -> Result<super::super::runtime::RuntimeStatus, String> {
        use super::super::{protected::Lifecycle, runtime};
        if matches!(self.lifecycle(), Lifecycle::RestartPreserving(_)) {
            runtime::observe_preserving_login(platform, &mut self.runner)
        } else {
            runtime::observe(platform, &mut self.runner)
        }
    }

    fn rollback_activation_observations(
        &mut self,
        paths: &super::super::runtime::RuntimePaths,
    ) -> BTreeMap<String, Result<Option<Live>, String>> {
        let mut recovery = SystemRecovery {
            module_control: self.module_control.clone(),
            lifecycle: self.lifecycle(),
            executable: &self.executable,
            connection: self.subc.as_deref(),
            platform: super::super::runtime::RuntimePlatform::current(),
            paths,
            runner: &mut self.runner,
        };
        self.targets
            .values()
            .filter(|item| self.journal_activations.contains_key(item.target.label()))
            .map(|item| {
                let mut control = recovery.control(&item.destination, None);
                (
                    item.target.label().into(),
                    activation::Control::live(&mut control, item.target.module_id()),
                )
            })
            .collect()
    }
}

impl SystemUpgradeBackend {
    pub(super) fn runtime_paths(&self) -> Result<super::super::runtime::RuntimePaths, String> {
        let root = self
            .inventory
            .manifest()
            .parent()
            .ok_or("installer manifest has no parent")?;
        let platform = super::super::runtime::RuntimePlatform::current();
        super::super::runtime::session_runtime_paths(
            platform,
            &root.join("bin"),
            &super::super::apply::user_home()?,
        )
    }

    pub(super) fn prepare_journal_target(
        &mut self,
        target: UpgradeTarget,
        candidate: &Path,
    ) -> Result<(), String> {
        if self.person_stopped() {
            // There is no live activation to verify or restore on rollback.
            return Ok(());
        }
        let destination = self.target(target)?.destination.clone();
        let module = target
            .module_id()
            .filter(|_| self.is_module_supervised(target));
        if !target.is_daemon() && module.is_none() {
            return Ok(());
        }
        let paths = self.runtime_paths()?;
        let platform = super::super::runtime::RuntimePlatform::current();
        if target.is_daemon() && platform == super::super::runtime::RuntimePlatform::Macos {
            let status = super::super::runtime::observe(platform, &mut self.runner)?;
            super::super::install_journal::registration::refuse_stopped_launch_agent(
                platform, status,
            )?;
        }
        let build = if target.is_daemon() {
            activation::installed_daemon_build(candidate)?
        } else {
            Build::Image {
                sha256: files::remembered_digest(candidate)?
                    .ok_or("upgrade candidate is missing")?,
            }
        };
        let mut recovery = SystemRecovery {
            module_control: self.module_control.clone(),
            lifecycle: self.lifecycle(),
            executable: &self.executable,
            connection: self.subc.as_deref(),
            platform,
            paths: &paths,
            runner: &mut self.runner,
        };
        let previous = activation::capture(&mut recovery.control(&destination, None), module)?;
        if let Some(module) =
            module.filter(|_| previous.module_disabled() && previous.live.is_none())
        {
            self.left_stopped.insert(module.into());
            return Ok(());
        }
        let transaction = self
            .inventory
            .transaction()
            .ok_or("upgrade target has no install transaction")?;
        let index = activation::prepare_with_before(
            transaction.journal(),
            &destination,
            module,
            previous,
            Some(build),
        )?;
        self.journal_activations
            .insert(target.label().to_owned(), index);
        Ok(())
    }

    pub(super) fn verify_journal_activation(
        &mut self,
        target: UpgradeTarget,
    ) -> Result<(), String> {
        let Some(&index) = self.journal_activations.get(target.label()) else {
            return Ok(());
        };
        if self.module_left_stopped(target) || self.module_still_down(target).is_some() {
            // There is no process that could prove which program it runs.
            let transaction = self
                .inventory
                .transaction()
                .ok_or("upgrade target has no install transaction")?;
            return transaction.journal().done(index);
        }
        let path = self.target(target)?.destination.clone();
        let paths = self.runtime_paths()?;
        let platform = super::super::runtime::RuntimePlatform::current();
        let mut recovery = SystemRecovery {
            module_control: self.module_control.clone(),
            lifecycle: self.lifecycle(),
            executable: &self.executable,
            connection: self.subc.as_deref(),
            platform,
            paths: &paths,
            runner: &mut self.runner,
        };
        let transaction = self
            .inventory
            .transaction()
            .ok_or("upgrade target has no install transaction")?;
        let step = transaction.journal().step(index);
        let mut control = recovery.control(&path, None);
        activation::wait_verified(step, &mut control)?;
        let reported_build = target
            .module_id()
            .and_then(|module| control.reported_module_build(module));
        transaction.journal().done_with_build(index, reported_build)
    }

    pub(super) fn journal_place(
        &mut self,
        target: UpgradeTarget,
        destination: &Path,
        prepared: &PreparedUpgradeAsset,
    ) -> Result<String, String> {
        use super::super::app_bundle::AppBundle;

        if !target.component.stops_before_upgrade_on(self.platform) {
            self.prepare_journal_target(target, &prepared.candidate)?;
            self.stop_for_final_copy(
                target,
                super::super::upgrade_executor::RESTART_COMPLETION_TIMEOUT,
            )?;
        }
        let bundle = AppBundle::for_release(self.platform, target.binary);
        super::super::app_bundle::check_place(
            destination,
            &prepared.candidate,
            target.binary,
            &self.inventory,
        )?;
        let new_destination = if matches!(bundle, Some(AppBundle::Daemon)) {
            let home = super::super::daemon_bundle::binary_home(destination)?;
            AppBundle::Daemon.destination(&home)
        } else {
            destination.to_owned()
        };
        if let Some(kind) = bundle
            .as_ref()
            .filter(|kind| matches!(kind, AppBundle::Menu) || new_destination != destination)
        {
            kind.check_destination(&new_destination, &self.inventory)?;
        }
        let notices_path = super::super::release_notices::path(
            self.inventory
                .manifest()
                .parent()
                .ok_or("installer manifest has no parent")?,
            target.component,
            target.label(),
        )?;
        let transaction = self
            .inventory
            .transaction()
            .ok_or("upgrade target has no install transaction")?;
        // A companion that is placed on its own touches no database. Those belong
        // to the module, which can still turn out not to be updated.
        let owner = target
            .component
            .module_id()
            .filter(|module| self.grouped_placement || target.module_id() == Some(*module));
        if let Some(module) = owner {
            if let Some(stores) = self.rollback.final_copies.remove(module) {
                super::super::upgrade_backup::copy_stores_again(module, &stores)?;
            }
            crate::window::upgrade_recording::record(|recording| recording.stores_in_use(module))?;
        }
        #[cfg(unix)]
        let app_placement = match &prepared.app_placement {
            Some(staged) => Some(staged.clone()),
            None if bundle.is_some() || prepared.replacement_step.is_some() => None,
            None => transaction.prepare_module_app(
                destination,
                &prepared.candidate,
                &mut self.runner,
            )?,
        };
        match (prepared.replacement_step, bundle) {
            #[cfg(unix)]
            _ if app_placement.is_some() => {
                let placement = app_placement.as_ref().expect("checked placement");
                transaction.place_module_app(placement, &mut self.runner)?;
            }
            (Some(step), _) => transaction.apply_replacement(step, &prepared.candidate)?,
            #[cfg(unix)]
            (None, Some(kind)) => {
                let source = kind
                    .containing_bundle(&prepared.candidate)
                    .ok_or("archive did not contain the expected app bundle")?;
                let target_bundle = kind
                    .containing_bundle(&new_destination)
                    .ok_or("managed executable path is not inside its app bundle")?;
                super::super::install_journal::bundle::place(
                    transaction.journal(),
                    target_bundle,
                    source,
                    &mut self.runner,
                )?;
            }
            (None, _) => transaction.replace(destination, &prepared.candidate)?,
        }
        super::super::release_notices::place(
            transaction,
            &notices_path,
            prepared.notices.as_deref(),
        )?;
        if let Some(bundle) = &prepared.cuda_bundle {
            bundle.place(destination, &prepared.candidate, &mut self.inventory)?;
        }
        if new_destination != destination {
            for kind in super::super::components::OWNED_BINARY_KINDS {
                if let Some(fields) = self
                    .inventory
                    .entry_for_path(kind, destination)
                    .and_then(Value::as_object)
                    .cloned()
                {
                    self.inventory.record(kind, &new_destination, fields);
                }
            }
            self.targets
                .get_mut(target.label())
                .expect("upgrade target")
                .destination = new_destination.clone();
        }
        let destination = new_destination.as_path();
        self.activated_inodes
            .insert(target.label().into(), destination_inode(destination)?);
        self.record_replacement_digest(target, destination, Some(&prepared.archive_sha256))?;
        if target.module_id().is_some() {
            let binary_home = destination.parent().ok_or("module binary has no parent")?;
            super::super::cli_faces::place(
                target.component,
                binary_home,
                target.binary,
                &mut self.inventory,
            )?;
        }
        #[cfg(windows)]
        super::super::cli_faces::refresh_copies(destination, &mut self.inventory)?;
        if target.is_self_replacing() {
            super::super::ckni::refresh_after_ck_replacement(
                destination,
                &mut self.inventory,
                super::super::ckni::Mechanism::CURRENT,
            )?;
        }
        if target.is_daemon() {
            if self
                .core_cut
                .nats
                .as_ref()
                .is_some_and(|nats| nats.needs_rewrite())
            {
                self.before_settings_line();
            }
            if let Some(nats) = self.core_cut.nats.as_mut() {
                nats.apply_recorded(&mut self.inventory)?;
            }
        }
        Ok(format!(
            "destination replaced; inode={}",
            destination_inode(destination)?
        ))
    }

    /// If going back would restore the databases of `target`'s module, end the
    /// module before they are copied for the last time. Otherwise the copy would
    /// lack what the module saves until its restart.
    pub(super) fn stop_for_final_copy(
        &mut self,
        target: UpgradeTarget,
        completion: Duration,
    ) -> Result<(), String> {
        let Some(module) = target.module_id().filter(|module| {
            self.rollback.final_copies.contains_key(*module)
                && self.journal_activations.contains_key(target.label())
        }) else {
            return Ok(());
        };
        crate::window::upgrade_recording::record(|recording| recording.note_stop(module))?;
        let destination = self.target(target)?.destination.clone();
        let paths = self.runtime_paths()?;
        let mut recovery = SystemRecovery {
            module_control: self.module_control.clone(),
            lifecycle: self.lifecycle(),
            executable: &self.executable,
            connection: self.subc.as_deref(),
            platform: super::super::runtime::RuntimePlatform::current(),
            paths: &paths,
            runner: &mut self.runner,
        };
        activation::stop_for_update(
            &mut recovery.control(&destination, None),
            module,
            completion,
        )
    }

    pub(super) fn stop_for_placement(
        &mut self,
        target: UpgradeTarget,
        timeout: Duration,
    ) -> Result<String, String> {
        let module = target
            .module_id()
            .ok_or("placement target is not a module")?;
        let destination = self.target(target)?.destination.clone();
        let workers = self
            .targets
            .values()
            .filter(|item| {
                item.target.component == target.component
                    && item.target.module_id().is_none()
                    && self.prepared.contains_key(item.target.label())
            })
            .collect::<Vec<_>>();
        // On some systems a release consists of the module's program alone.
        let needs_workers =
            components::component_binaries_for_target(target.component, self.platform).len() > 1;
        if workers.is_empty() && needs_workers {
            return Err("placement target has no managed worker".into());
        }
        if workers
            .iter()
            .any(|worker| worker.destination.parent() != destination.parent())
        {
            return Err(format!(
                "{target} and its workers must be installed in the same folder"
            ));
        }
        if std::iter::once(&target)
            .chain(workers.iter().map(|worker| &worker.target))
            .any(|member| {
                !self
                    .prepared
                    .get(member.label())
                    .is_some_and(PreparedUpgradeAsset::is_staged)
            })
        {
            return Err(format!(
                "{target} and its workers must all be ready for replacement before stopping"
            ));
        }
        let candidate = &self
            .prepared
            .get(target.label())
            .ok_or("no verified module candidate")?
            .candidate;
        let build = Build::Image {
            sha256: files::remembered_digest(candidate)?.ok_or("upgrade candidate is missing")?,
        };
        let paths = self.runtime_paths()?;
        let mut recovery = SystemRecovery {
            module_control: self.module_control.clone(),
            lifecycle: self.lifecycle(),
            executable: &self.executable,
            connection: self.subc.as_deref(),
            platform: super::super::runtime::RuntimePlatform::current(),
            paths: &paths,
            runner: &mut self.runner,
        };
        let mut control = recovery.control(&destination, None);
        let prior = activation::capture(&mut control, Some(module))?;
        if !prior.module_enabled() {
            if prior.live.is_some() {
                return Err(format!(
                    "{module} is disabled but still running; retry after it exits"
                ));
            }
            if prior.module_disabled() {
                self.left_stopped.insert(module.into());
            }
            return Ok("module was not enabled; left stopped".into());
        }
        // Write the old live image and enabled state before issuing stop. An
        // interrupted upgrade restores both images before re-enabling the module.
        let transaction = self
            .inventory
            .transaction()
            .ok_or("module stop has no install transaction")?;
        let index = activation::prepare_with_before(
            transaction.journal(),
            &destination,
            Some(module),
            prior,
            Some(build),
        )?;
        self.journal_activations
            .insert(target.label().into(), index);
        stop_module_and_wait(&mut control, module, timeout)?;
        Ok("module disabled and no longer live".into())
    }

    pub(super) fn start_after_placement(
        &mut self,
        target: UpgradeTarget,
    ) -> Result<String, String> {
        if !self.journal_activations.contains_key(target.label()) {
            return Ok("module was not stopped for upgrade; left stopped".into());
        }
        let module = target
            .module_id()
            .ok_or("placement target is not a module")?;
        let destination = self.target(target)?.destination.clone();
        let paths = self.runtime_paths()?;
        let mut recovery = SystemRecovery {
            module_control: self.module_control.clone(),
            lifecycle: self.lifecycle(),
            executable: &self.executable,
            connection: self.subc.as_deref(),
            platform: super::super::runtime::RuntimePlatform::current(),
            paths: &paths,
            runner: &mut self.runner,
        };
        activation::Control::start(&mut recovery.control(&destination, None), Some(module))?;
        Ok("start acknowledged".into())
    }

    pub(super) fn close_upgrade_journal(&mut self, commit: bool) -> Result<(), String> {
        let paths = self.runtime_paths()?;
        let mut recovery = SystemRecovery {
            module_control: self.module_control.clone(),
            lifecycle: self.lifecycle(),
            executable: &self.executable,
            connection: self.subc.as_deref(),
            platform: super::super::runtime::RuntimePlatform::current(),
            paths: &paths,
            runner: &mut self.runner,
        };
        if commit {
            self.inventory.commit_transaction(&mut recovery)?;
            #[cfg(feature = "test-support")]
            crate::setup::install_journal::crash_hook("upgrade-part-committed");
        } else {
            self.inventory.undo_transaction(&mut recovery)?;
        }
        self.journal_activations.clear();
        self.activated_inodes.clear();
        self.rollback.started.clear();
        self.grouped_placement = false;
        Ok(())
    }

    pub(super) fn retire_flat_daemon(&mut self) -> Result<(), String> {
        if self.platform != AlphaTarget::DarwinArm64 {
            return Ok(());
        }
        // The update's own target for ck-subc is by now the program inside the
        // app bundle, so the old flat file's place has to be spelled out.
        let flat = self.binary_folder()?.join("ck-subc");
        self.retire_owned_file(&flat, None)
    }

    /// Without NVIDIA's driver the engine can't use its program for NVIDIA
    /// cards. A new version of the engine takes an installed copy away, because
    /// it would be from the old version. Returns whether it did.
    pub(super) fn retire_nvidia_part(&mut self, engine: UpgradeTarget) -> Result<bool, String> {
        if nvidia_driver::present() {
            return Ok(false);
        }
        let home = self
            .target(engine)?
            .destination
            .parent()
            .ok_or("engine program has no parent")?
            .to_owned();
        match cuda_bundle::retire(&home, self.platform, &mut self.inventory)? {
            cuda_bundle::Retired::NotInstalled => Ok(false),
            cuda_bundle::Retired::Removed => Ok(true),
            cuda_bundle::Retired::LeftInPlace(reason) => {
                super::super::presentation::log(format!(
                    "the part for NVIDIA cards was left in place: {reason}"
                ));
                Ok(false)
            }
        }
    }

    pub(super) fn retire_unlisted_optional_companions(
        &mut self,
        component: Component,
    ) -> Result<(), String> {
        for &binary in components::component_optional_binaries_for_target(component, self.platform)
        {
            let listed = self
                .assets
                .signed_index()
                .components
                .get(component.label())
                .and_then(|entry| entry.assets.get(self.platform.label()))
                .is_some_and(|assets| assets.contains_key(binary));
            if !listed {
                self.retire_owned_bin_file(binary, component)?;
            }
        }
        Ok(())
    }

    fn binary_folder(&self) -> Result<PathBuf, String> {
        let root = self
            .inventory
            .manifest()
            .parent()
            .ok_or("installer manifest has no parent")?;
        Ok(root.join("bin"))
    }

    pub(super) fn retire_owned_bin_file(
        &mut self,
        binary: &str,
        component: Component,
    ) -> Result<(), String> {
        let folder = self.binary_folder()?;
        let path = self.targets.get(binary).map_or_else(
            || folder.join(components::platform_binary(binary)),
            |target| target.destination.clone(),
        );
        self.retire_owned_file(&path, Some((component, binary)))
    }

    /// Removes a file that setup installed and an update no longer needs, with
    /// its inventory rows. `notices` is the component and program whose license
    /// notices go as well.
    fn retire_owned_file(
        &mut self,
        path: &Path,
        notices: Option<(Component, &str)>,
    ) -> Result<(), String> {
        for kind in components::OWNED_BINARY_KINDS {
            if let Some(row) = self.inventory.entry_for_path(kind, path) {
                let expected = row.get("sha256").and_then(Value::as_str);
                if let Some(digest) = files::digest(path)? {
                    if expected != Some(&digest) {
                        return Err(format!(
                            "refusal: legacy binary {} differs from the inventory",
                            path.display()
                        ));
                    }
                    self.inventory
                        .transaction()
                        .ok_or("legacy retirement has no install transaction")?
                        .remove(path)?;
                }
                if let Some((component, binary)) = notices {
                    super::super::release_notices::remove(&mut self.inventory, component, binary)?;
                }
                self.inventory.remove_owned_path(kind, path);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod retirement_tests {
    use super::*;
    use crate::setup::install_journal::bootstrap::FileRecovery;
    use cortexkit_test_support::ScratchDir;

    #[test]
    fn verified_synapse_upgrade_retires_only_the_managed_opctl() {
        let root = ScratchDir::new("synapse-retirement");
        let bin = root.join("bin");
        fs::create_dir(&bin).unwrap();
        let target = super::super::tests::upgrade_target("ck-synapse");
        let mut backend = super::super::tests::managed_backend(
            &root,
            target,
            &bin.join(components::platform_binary(target.binary)),
        );
        let binary = components::platform_binary("ck-synapse-opctl");
        let managed = bin.join(&binary);
        let outside = root.join(&binary);
        for path in [&managed, &outside] {
            fs::write(path, b"old synapse control tool").unwrap();
            backend.inventory.record(
                "managed-binary",
                path,
                serde_json::Map::from_iter([(
                    "sha256".into(),
                    files::digest(path).unwrap().unwrap().into(),
                )]),
            );
        }
        backend.inventory.save().unwrap();

        backend.inventory.start_transaction().unwrap();
        backend
            .retire_owned_bin_file("ck-synapse-opctl", Component::Synapse)
            .unwrap();
        assert!(!managed.exists());
        backend
            .inventory
            .undo_transaction(&mut FileRecovery)
            .unwrap();
        assert_eq!(fs::read(&managed).unwrap(), b"old synapse control tool");
        assert!(backend.inventory.owns_path("managed-binary", &managed));

        backend.inventory.start_transaction().unwrap();
        backend.finish_verified(target).unwrap();
        assert!(!managed.exists());
        assert!(outside.is_file());
        assert!(backend.inventory.owns_path("managed-binary", &outside));
        let committed =
            Inventory::read(backend.inventory.manifest().to_owned(), "linux-x64").unwrap();
        assert!(!committed.owns_path("managed-binary", &managed));

        fs::write(&managed, b"operator's program").unwrap();
        backend.inventory.start_transaction().unwrap();
        backend.finish_verified(target).unwrap();
        assert_eq!(fs::read(&managed).unwrap(), b"operator's program");
    }

    /// The service was a single file in `bin` once and is an app bundle now.
    /// Only the old file goes, never the program that was just placed.
    #[cfg(unix)]
    #[test]
    fn the_mac_service_loses_its_old_flat_file_and_keeps_its_bundle() {
        for flat_is_left in [true, false] {
            let root = ScratchDir::new("flat-daemon-retirement");
            let flat = root.join("bin/ck-subc");
            let bundled = root.join("apps/Subconscious.app/Contents/MacOS/ck-subc");
            let target = super::super::tests::upgrade_target("ck-subc");
            for path in [&flat, &bundled] {
                fs::create_dir_all(path.parent().unwrap()).unwrap();
            }
            let mut backend = super::super::tests::managed_backend(&root, target, &bundled);
            backend.platform = AlphaTarget::DarwinArm64;
            let mut programs = vec![(&bundled, &b"the new service"[..])];
            if flat_is_left {
                programs.push((&flat, b"the old service"));
            }
            for (path, bytes) in programs {
                fs::write(path, bytes).unwrap();
                let digest = files::digest(path).unwrap().unwrap();
                let row = serde_json::Map::from_iter([("sha256".into(), digest.into())]);
                backend.inventory.record("managed-binary", path, row);
            }
            backend.inventory.save().unwrap();

            backend.inventory.start_transaction().unwrap();
            backend.retire_flat_daemon().unwrap();

            assert!(!flat.exists());
            assert!(!backend.inventory.owns_path("managed-binary", &flat));
            assert_eq!(fs::read(&bundled).unwrap(), b"the new service");
            assert!(backend.inventory.owns_path("managed-binary", &bundled));
        }
    }

    /// On macOS every release has the host, so it can't be added there.
    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn upgrade_adds_the_native_host_only_when_the_release_has_it_and_undo_removes_it() {
        use crate::{
            setup::{
                planner::plan_upgrade,
                update_cache::{CachedRelease, UpdateMetadata, UPDATE_CACHE_FORMAT_VERSION},
                upgrade_backup::plan_backup_at,
                UpgradeOperation,
            },
            window::{RevertOutcome, Windows},
        };

        let platform = components::host_alpha_target();
        for listed in [true, false] {
            let root = ScratchDir::new("cerebellum-native-host-added");
            let bin = root.join("bin");
            fs::create_dir_all(&bin).unwrap();
            let module = super::super::tests::upgrade_target("ck-cerebellum");
            let native = super::super::tests::upgrade_target(components::NATIVE_HOST);
            let main_path = bin.join(module.binary);
            let native_path = bin.join(native.binary);
            super::super::tests::version_binary(&main_path, "0.1.0");
            let old_main = fs::read(&main_path).unwrap();
            let mut backend = super::super::tests::managed_backend(&root, module, &main_path);
            backend.platform = platform;
            for (field, value) in [
                ("sha256", files::digest(&main_path).unwrap().unwrap()),
                ("archive_sha256", "33".repeat(32)),
                ("version", "0.1.0".into()),
            ] {
                backend
                    .inventory
                    .update_owned_string("managed-binary", &main_path, field, value)
                    .unwrap();
            }
            let config = root.join("subc.jsonc");
            // Without its own data home, the undo would read this computer's real one.
            let settings = serde_json::json!({
                "version": 1,
                "storage": {"backend": "sqlite", "data_home": root.join("data")},
            });
            fs::write(&config, settings.to_string()).unwrap();
            backend
                .inventory
                .record("configuration", &config, serde_json::Map::new());
            backend.inventory.save().unwrap();

            let discovered = super::super::discover_managed_upgrade_targets(
                &backend.inventory,
                &backend.executable,
                None,
            )
            .unwrap();
            assert_eq!(
                discovered
                    .iter()
                    .map(|item| item.target)
                    .collect::<Vec<_>>(),
                [module, native]
            );
            let asset = |digit: &str| {
                serde_json::json!({
                    "url": "https://example.invalid/program.zip",
                    "sha256": digit.repeat(32),
                })
            };
            let mut assets = serde_json::json!({"ck-cerebellum": asset("11")});
            if listed {
                assets[components::NATIVE_HOST] = asset("22");
            }
            let index: ReleaseIndex = serde_json::from_value(serde_json::json!({
                "schema": 1,
                "channel": "alpha",
                "generated_at_ms": 0,
                "components": {"cerebellum": {
                    "release": "cerebellum-v0.2.0",
                    "version": "0.2.0",
                    "assets": {platform.label(): assets},
                }},
            }))
            .unwrap();
            backend.assets = ReleaseUpgradeAssetFetcher::from_index(index.clone());
            let release = |digest: Option<&str>| CachedRelease {
                version: "0.2.0".into(),
                sha256: digest.map(|digit| digit.repeat(32)),
                reports_release_version: true,
            };
            let metadata = UpdateMetadata {
                format_version: UPDATE_CACHE_FORMAT_VERSION,
                checked_at_unix_secs: 0,
                targets: BTreeMap::from([
                    (module.label().into(), release(Some("11"))),
                    (native.label().into(), release(listed.then_some("22"))),
                ]),
            };
            let observed = super::super::observed_upgrade_targets(
                &metadata,
                &discovered,
                Ok(BTreeSet::from(["cerebellum".into()])),
                Some(&index),
            );
            let plan = plan_upgrade(&observed);
            let rendered = plan.render();
            assert!(plan.is_authorized(), "{rendered}");
            let placed = plan
                .operations
                .iter()
                .filter_map(|operation| match operation {
                    UpgradeOperation::ReplaceDestination { target } => Some(*target),
                    _ => None,
                })
                .collect::<Vec<_>>();
            if !listed {
                assert_eq!(placed, [module]);
                assert!(!rendered.contains(components::NATIVE_HOST), "{rendered}");
                continue;
            }
            assert_eq!(placed, [native, module]);

            for item in &discovered {
                backend
                    .targets
                    .insert(item.target.label().into(), item.clone());
            }
            backend.new_companions.insert(native.label().into());
            let backup = plan_backup_at(
                root.path().to_owned(),
                &backend.inventory,
                &plan,
                &discovered,
                &index,
                None,
                false,
            )
            .unwrap();
            let candidate = root.join("new-main");
            super::super::tests::version_binary(&candidate, "0.2.0");
            backup
                .apply(None, true, || {
                    for (target, bytes) in [
                        (native, b"native host".to_vec()),
                        (module, fs::read(&candidate).unwrap()),
                    ] {
                        super::super::tests::stage_candidate(&mut backend, &root, target, &bytes);
                        backend.create_rollback_copy(target).unwrap();
                        backend.replace_destination(target).unwrap();
                        // Running these bytes would fail: the host is never probed.
                        backend.warm_execute(target).unwrap();
                    }
                    for target in [native, module] {
                        backend.post_verify(target).unwrap();
                        backend.finish_verified(target).unwrap();
                    }
                })
                .unwrap();
            assert_eq!(fs::read(&native_path).unwrap(), b"native host");
            assert!(backend
                .inventory
                .owns_path("binary-placement", &native_path));
            assert_ne!(fs::read(&main_path).unwrap(), old_main);
            drop(backend);

            let result = Windows::at(&root, None).unwrap().undo_with_test_stack();
            assert_eq!(
                result.outcome,
                RevertOutcome::Reverted,
                "{}",
                result.human()
            );
            assert!(!native_path.exists());
            assert_eq!(fs::read(&main_path).unwrap(), old_main);
            let inventory =
                Inventory::load_snapshot(root.join("installer-manifest.json"), "test").unwrap();
            assert!(!inventory.owns_path("binary-placement", &native_path));
            assert!(inventory.owns_path("managed-binary", &main_path));
        }
    }

    #[cfg(unix)]
    #[test]
    fn cerebellum_upgrade_removes_unlisted_helpers_and_undo_restores_them() {
        use crate::{
            setup::{planner::plan_upgrade, upgrade_backup::plan_backup_at, UpgradeOperation},
            window::{RevertOutcome, Windows},
        };

        let root = ScratchDir::new("cerebellum-companion-upgrade-undo");
        let bin = root.join("bin");
        fs::create_dir_all(&bin).unwrap();
        let module = UpgradeTarget {
            component: Component::Cerebellum,
            binary: "ck-cerebellum",
            module_id: Some("cerebellum"),
        };
        let native = UpgradeTarget {
            component: Component::Cerebellum,
            binary: "ck-cerebellum-native-host",
            module_id: None,
        };
        let pim = UpgradeTarget {
            component: Component::Cerebellum,
            binary: "ck-cerebellum-pim",
            module_id: None,
        };
        let fda = UpgradeTarget {
            component: Component::Cerebellum,
            binary: "ck-cerebellum-fda",
            module_id: None,
        };
        let roster = [module, native, pim, fda];
        let main_path = bin.join(module.binary);
        fs::write(&main_path, b"old cerebellum").unwrap();
        let mut backend = super::super::tests::managed_backend(&root, module, &main_path);
        backend.platform = AlphaTarget::DarwinArm64;
        for target in roster.iter().copied().skip(1) {
            let path = bin.join(target.binary);
            fs::write(&path, format!("old {}", target.binary)).unwrap();
            backend.inventory.record(
                "managed-binary",
                &path,
                serde_json::Map::from_iter([
                    (
                        "sha256".into(),
                        Value::String(files::digest(&path).unwrap().unwrap()),
                    ),
                    ("archive_sha256".into(), Value::String("old-archive".into())),
                ]),
            );
            backend.targets.insert(
                target.label().into(),
                ManagedUpgradeTarget {
                    target,
                    destination: path,
                    installed_version: "version not reported".into(),
                    installed_archive_sha256: Some("old-archive".into()),
                    registration_channel_missing: false,
                    waiting_archive_sha256: None,
                },
            );
        }
        let config = root.join("subc.jsonc");
        // Without its own data home, the undo would read this computer's real one.
        let settings = serde_json::json!({
            "version": 1,
            "storage": {"backend": "sqlite", "data_home": root.join("data")},
        });
        fs::write(&config, settings.to_string()).unwrap();
        backend
            .inventory
            .record("configuration", &config, serde_json::Map::new());
        backend.inventory.save().unwrap();
        let index: ReleaseIndex = serde_json::from_value(serde_json::json!({
            "schema": 1,
            "channel": "alpha",
            "generated_at_ms": 0,
            "components": {
                "cerebellum": {
                    "release": "cerebellum-v2.0.0",
                    "version": "2.0.0",
                    "assets": {"darwin-arm64": {
                        "ck-cerebellum": {
                            "url": "https://example.invalid/ck-cerebellum.zip",
                            "sha256": "11".repeat(64)
                        },
                        "ck-cerebellum-native-host": {
                            "url": "https://example.invalid/ck-cerebellum-native-host.zip",
                            "sha256": "22".repeat(64)
                        }
                    }}
                }
            }
        }))
        .unwrap();
        backend.assets = ReleaseUpgradeAssetFetcher::from_index(index.clone());
        let mut observed = UpgradeObserved::for_roster(roster.to_vec());
        observed.platform =
            super::super::super::model::PlatformObservation::Supported(AlphaTarget::DarwinArm64);
        for target in [module, pim, fda] {
            observed.targets.insert(
                target.label().into(),
                UpgradeState::UpdateAvailable {
                    from: String::new(),
                    to: "2.0.0".into(),
                    reason: None,
                },
            );
        }
        for target in [pim, fda] {
            observed
                .releases
                .insert(target.label().into(), ReleaseAvailability::NotRequired);
        }
        let plan = plan_upgrade(&observed);
        assert!(plan.is_authorized(), "{plan:?}");
        for target in [pim, fda] {
            assert!(!plan.operations.iter().any(|operation| matches!(
                operation,
                UpgradeOperation::ReplaceDestination { target: candidate } if *candidate == target
            )));
        }
        let discovered = roster
            .iter()
            .map(|target| backend.targets[target.label()].clone())
            .collect::<Vec<_>>();
        let backup = plan_backup_at(
            root.path().to_owned(),
            &backend.inventory,
            &plan,
            &discovered,
            &index,
            None,
            false,
        )
        .unwrap();
        let new_main = root.join("new-main");
        let new_native = root.join("new-native");
        fs::write(&new_main, b"new cerebellum").unwrap();
        fs::write(&new_native, b"new native host").unwrap();
        backup
            .apply(None, true, || {
                backend.inventory.start_transaction().unwrap();
                let transaction = backend.inventory.transaction().unwrap();
                transaction.replace(&main_path, &new_main).unwrap();
                transaction
                    .replace(&bin.join(native.binary), &new_native)
                    .unwrap();
                backend.finish_verified(module).unwrap();
            })
            .unwrap();
        assert_eq!(fs::read(&main_path).unwrap(), b"new cerebellum");
        assert_eq!(
            fs::read(bin.join(native.binary)).unwrap(),
            b"new native host"
        );
        for target in [pim, fda] {
            assert!(!bin.join(target.binary).exists());
            assert!(!backend
                .inventory
                .owns_path("managed-binary", &bin.join(target.binary)));
        }
        drop(backend);

        let result = Windows::at(&root, None).unwrap().undo_with_test_stack();
        assert_eq!(
            result.outcome,
            RevertOutcome::Reverted,
            "{}",
            result.human()
        );
        assert_eq!(fs::read(&main_path).unwrap(), b"old cerebellum");
        assert_eq!(
            fs::read(bin.join(native.binary)).unwrap(),
            b"old ck-cerebellum-native-host"
        );
        let inventory =
            Inventory::load_snapshot(root.join("installer-manifest.json"), "test").unwrap();
        for target in [pim, fda] {
            let path = bin.join(target.binary);
            assert_eq!(
                fs::read(&path).unwrap(),
                format!("old {}", target.binary).as_bytes()
            );
            assert!(inventory.owns_path("managed-binary", &path));
        }
    }
}

#[cfg(test)]
mod prompt_tests {
    use super::*;
    use crate::setup::runtime::{CommandResult, CommandRunner, RuntimePlatform};

    struct Stopped;
    impl CommandRunner for Stopped {
        fn run(&mut self, _: &str, _: &[String]) -> Result<CommandResult, String> {
            Ok(CommandResult::default())
        }
    }

    #[test]
    fn keeping_an_unconfirmed_release_ignores_a_liveness_change_at_the_prompt() {
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        };

        struct Liveness(Arc<AtomicBool>);
        impl CommandRunner for Liveness {
            fn run(&mut self, program: &str, args: &[String]) -> Result<CommandResult, String> {
                let live = self.0.load(Ordering::Relaxed);
                let task = crate::setup::runtime::asks_for_windows_task_state(program, args);
                Ok(CommandResult {
                    success: live || !args.iter().any(|arg| arg == "is-active"),
                    exit_code: Some(if live || !args.iter().any(|arg| arg == "is-active") {
                        0
                    } else {
                        1
                    }),
                    stdout: if task {
                        if live { "Running" } else { "Ready" }.into()
                    } else if live {
                        "state = running".into()
                    } else {
                        String::new()
                    },
                    ..Default::default()
                })
            }
        }
        let root = cortexkit_test_support::ScratchDir::new("app-rollback-keep");
        let target = super::super::tests::upgrade_target("ck-aft");
        let path = root.join("ck-aft");
        fs::write(&path, b"candidate").unwrap();
        let mut backend = super::super::tests::managed_backend(&root, target, &path);
        let live = Arc::new(AtomicBool::new(false));
        backend.runner = Box::new(Liveness(live.clone()));
        let manifest = backend.inventory.manifest().to_owned();
        backend
            .retain_app_hold(InstallHold::take(&manifest, "app fixture", Duration::ZERO).unwrap());
        backend.inventory.start_transaction().unwrap();
        backend
            .inventory
            .transaction()
            .unwrap()
            .write(&path, b"unconfirmed", 0o600)
            .unwrap();
        let paths = super::super::super::runtime::runtime_paths(
            RuntimePlatform::current(),
            &root.join("bin"),
            root.path(),
        );
        backend.pause_app_rollback_at(paths).unwrap();
        live.store(true, Ordering::Relaxed);
        backend
            .resume_app_rollback(RollbackDecision::Declined)
            .unwrap();
        backend
            .inventory
            .leave_transaction_unconfirmed(false)
            .unwrap();
        assert_eq!(fs::read(path).unwrap(), b"unconfirmed");
        assert!(super::super::super::install_journal::Journal::exists(&manifest).unwrap());
    }

    #[test]
    fn an_upgrade_rollback_answer_cannot_overwrite_another_installers_recovery() {
        let root = cortexkit_test_support::ScratchDir::new("app-rollback-confirmation");
        let target = super::super::tests::upgrade_target("ck-aft");
        let path = root.join("ck-aft");
        fs::write(&path, b"candidate").unwrap();
        let mut backend = super::super::tests::managed_backend(&root, target, &path);
        backend.runner = Box::new(Stopped);
        let manifest = backend.inventory.manifest().to_owned();
        let hold = InstallHold::take(&manifest, "app fixture", Duration::ZERO).unwrap();
        backend.retain_app_hold(hold);
        backend.inventory.start_transaction().unwrap();
        backend
            .inventory
            .transaction()
            .unwrap()
            .write(&path, b"unconfirmed", 0o600)
            .unwrap();
        let paths = super::super::super::runtime::runtime_paths(
            RuntimePlatform::current(),
            &root.join("bin"),
            root.path(),
        );
        backend.pause_app_rollback_at(paths).unwrap();
        assert!(!InstallHold::is_held(&manifest));
        let other = InstallHold::take(&manifest, "other fixture", Duration::ZERO).unwrap();
        super::super::super::install_journal::bootstrap::recover_locked(
            &manifest,
            &mut super::super::super::install_journal::bootstrap::FileRecovery,
            false,
        )
        .unwrap();
        drop(other);
        let refusal = backend
            .resume_app_rollback(RollbackDecision::Accepted)
            .unwrap_err();
        assert!(refusal.contains("installer.journal"), "{refusal}");
        assert!(refusal.contains("changed while waiting for confirmation"));
        assert_eq!(fs::read(path).unwrap(), b"candidate");
    }
}
