use super::super::synapse::{cuda_bundle, nvidia_driver};
use super::super::{
    components::{self, ArtifactSource, ReleaseArtifactSource, OWNED_BINARY_KINDS},
    index_publication,
    install_journal::{activation, activation::Control, files, system::SystemRecovery, Build},
    model::{AlphaTarget, ProgramFiles},
    release_index::SignedIndex,
    upgrade::stop_module_and_wait,
    upgrade_executor::RESTART_COMPLETION_TIMEOUT,
};
use super::*;
use crate::setup::app_bundle;
use cortexkit_release_index::{kept, IndexComponent, ReleaseIndex};

#[cfg(all(test, unix))]
mod tests;

struct Program<'a> {
    binary: &'static str,
    path: PathBuf,
    receipt: Option<&'a Value>,
}

impl Program<'_> {
    fn recorded(&self, field: &str) -> Option<&str> {
        self.receipt?.get(field)?.as_str().filter(|s| !s.is_empty())
    }
}

fn programs<'a>(
    component: Component,
    binary_home: &Path,
    inventory: &'a Inventory,
    target: AlphaTarget,
) -> Vec<Program<'a>> {
    components::component_binaries_for_target(component, target)
        .iter()
        .chain(components::component_optional_binaries_for_target(
            component, target,
        ))
        .map(|&binary| {
            let path = if component == Component::AlfonsoDesktop {
                components::installed_binary_path(binary_home, binary, inventory)
            } else {
                components::desired_binary_path(binary_home, binary)
            };
            let receipt = OWNED_BINARY_KINDS
                .iter()
                .find_map(|kind| inventory.entry_for_path(kind, &path));
            Program {
                binary,
                path,
                receipt,
            }
        })
        .collect()
}

pub(super) fn has_release_receipt(
    component: Component,
    binary_home: &Path,
    inventory: &Inventory,
    target: AlphaTarget,
) -> bool {
    programs(component, binary_home, inventory, target)
        .iter()
        .any(|program| {
            program.recorded("archive_sha256").is_some() || program.recorded("sha256").is_some()
        })
}

fn matching_entry<'a>(
    index: &'a ReleaseIndex,
    component: Component,
    target: AlphaTarget,
    programs: &[Program<'_>],
) -> Option<&'a IndexComponent> {
    let entry = index.components.get(component.label())?;
    let assets = entry.assets.get(target.label())?;
    let primary = programs.first()?;
    let version = primary.recorded("version");
    let reported = assets.get(primary.binary)?.reports.as_deref();
    if version.is_some() && version != entry.version.as_deref() && version != reported {
        return None;
    }
    // At least one digest receipt must pin the release. A self-reported version
    // alone does not distinguish two sets of assets published with the same tag.
    let mut pinned = false;
    for program in programs {
        if let Some(expected) = program.recorded("archive_sha256") {
            pinned = true;
            if !assets
                .get(program.binary)
                .is_some_and(|asset| asset.sha256.eq_ignore_ascii_case(expected))
            {
                return None;
            }
        } else if program.receipt.is_some() {
            let asset = assets.get(program.binary)?;
            if let (Some(expected), Some(executable)) =
                (program.recorded("sha256"), &asset.executable_sha256)
            {
                if !executable.eq_ignore_ascii_case(expected) {
                    return None;
                }
                pinned = true;
            }
        }
    }
    pinned.then_some(entry)
}

fn installed_index(
    current: &SignedIndex,
    root: &Path,
    component: Component,
    target: AlphaTarget,
    programs: &[Program<'_>],
) -> Option<SignedIndex> {
    if matching_entry(current, component, target, programs).is_some() {
        return Some(current.clone());
    }
    let mut matched = None;
    let keys = subc_daemon::release_trust::keys_for_kept(root);
    for generation in kept::generation_names(root).ok()? {
        // A retired key can still prove checksums for an already installed version.
        let Ok(pair) = crate::setup::kept_app::read_generation(root, &generation, &keys) else {
            continue;
        };
        let Some(entry) = matching_entry(&pair.index, component, target, programs) else {
            continue;
        };
        let assets = &entry.assets[target.label()];
        let identity = (
            entry.release.clone(),
            entry.version.clone(),
            programs
                .iter()
                .map(|program| {
                    assets
                        .get(program.binary)
                        .map(|asset| asset.sha256.to_ascii_lowercase())
                })
                .collect::<Vec<_>>(),
        );
        if let Some((prior, _)) = &matched {
            if prior != &identity {
                return None;
            }
            continue;
        }
        matched = Some((identity, pair));
    }
    matched.map(|(_, index)| index)
}

struct Inspection {
    version: String,
    problems: Vec<String>,
    download_bytes: u64,
    programs: Vec<CheckedProgram>,
    source: ReleaseArtifactSource,
}

struct CheckedProgram {
    binary: &'static str,
    path: PathBuf,
    expected: Option<String>,
    matches: bool,
}

fn inspect(
    current: &SignedIndex,
    target: AlphaTarget,
    component: Component,
    binary_home: &Path,
    inventory: &Inventory,
) -> Result<Inspection, String> {
    let name = component.repair_name();
    let programs = programs(component, binary_home, inventory, target);
    let index = installed_index(current, &index_publication::root(inventory.manifest()), component, target, &programs)
        .ok_or_else(|| {
            let version = programs.first().and_then(|program| program.recorded("version"));
            version.map_or_else(
                || format!("The installed release of {name} isn't in the release list any more; run `ck upgrade`."),
                |version| format!("{name} {version} isn't in the release list any more; run `ck upgrade`."),
            )
        })?;
    let entry = &index.components[component.label()];
    let version = entry.version.as_ref().unwrap_or(&entry.release).clone();
    let assets = &entry.assets[target.label()];
    let download_bytes = programs
        .iter()
        .filter_map(|program| assets.get(program.binary))
        .map(|asset| asset.bytes)
        .sum();
    let binaries = programs
        .iter()
        .filter(|program| assets.contains_key(program.binary))
        .map(|program| program.binary)
        .collect::<Vec<_>>();
    let mut source = ReleaseArtifactSource::from_signed_index(index, target);
    source.set_download_context(component, false);
    let mut problems = Vec::new();
    let mut selected = Vec::new();
    for program in programs
        .into_iter()
        .filter(|program| binaries.contains(&program.binary))
    {
        let path = components::display_home_path(&program.path);
        let app = match program.receipt {
            Some(receipt) => app_bundle::damage(&program.path, receipt)
                .map_err(|error| format!("{name}: {error}"))?,
            None => None,
        };
        if app == Some(app_bundle::AppDamage::LinkedElsewhere) {
            return Err(format!(
                "{name}: {path} is a link that setup didn't make; move it aside before repairing."
            ));
        }
        let actual =
            files::program_digest(&program.path).map_err(|error| format!("{name}: {error}"))?;
        let expected = program.recorded("sha256").map(str::to_ascii_lowercase);
        let problem = match &actual {
            None => Some("is missing"),
            Some(_) if program.receipt.is_none() => {
                return Err(format!(
                    "{name}: {path} isn't managed by setup; move it aside before repairing."
                ));
            }
            Some(_) if app.is_some() => Some("has changed in its app"),
            Some(actual) => {
                let expected = match &expected {
                    Some(expected) => expected.clone(),
                    None => components::digest_file(
                        &source
                            .prefetch_program(component, program.binary, false)?
                            .candidate,
                    )?,
                };
                (actual != &expected).then_some("has changed")
            }
        };
        if let Some(problem) = problem {
            problems.push(format!("{name}: {path} {problem}."));
        }
        selected.push(CheckedProgram {
            binary: program.binary,
            path: program.path,
            expected,
            matches: problem.is_none(),
        });
    }
    // Without the driver the program isn't part of this release, so nothing
    // could put its side files back.
    if cuda_bundle::applies(component, target, cuda_bundle::WORKER) && nvidia_driver::present() {
        for path in cuda_bundle::owned_paths(binary_home, inventory)? {
            let actual = files::digest(&path)?;
            let expected = inventory
                .entry_for_path("managed-binary", &path)
                .and_then(|row| row["sha256"].as_str());
            if actual.is_none() || actual.as_deref() != expected {
                let state = if actual.is_none() {
                    "is missing"
                } else {
                    "has changed"
                };
                problems.push(format!(
                    "{name}: {} {state}.",
                    components::display_home_path(&path)
                ));
            }
        }
    }
    Ok(Inspection {
        version,
        problems,
        download_bytes,
        programs: selected,
        source,
    })
}

impl SetupBackend {
    pub(super) fn observe_installed_module(
        &mut self,
        component: Component,
        request: &SetupRequest,
    ) -> Result<Option<SetupObserved>, String> {
        let target = self.artifacts.target();
        if !has_release_receipt(component, &self.paths.binary_home, &self.inventory, target) {
            return Ok(None);
        }
        let installed_core_version = self.observed_core_version();
        let current = self.artifacts.loaded_index()?.clone();
        let mut observed = SetupObserved::unconfigured_current_host();
        observed.platform = PlatformObservation::Supported(target);
        observed.daemon_running = self.runtime_status.live;
        observed.installed_core_version = installed_core_version;
        observed.available_core_version = current
            .components
            .get("core")
            .and_then(|entry| entry.version.clone());
        observed
            .components
            .insert(component, ComponentState::Correct);
        if components::is_installed(
            Component::Claustrum,
            &self.paths.binary_home,
            &self.inventory,
        ) {
            observed
                .components
                .insert(Component::Claustrum, ComponentState::Correct);
        }
        let name = component.repair_name();
        // Do not download fallback archives on a developer install.
        let developer = observed
            .installed_core_version
            .as_deref()
            .zip(observed.available_core_version.as_deref())
            .is_some_and(|(installed, latest)| {
                super::super::planner::version_is_newer(installed, latest)
            });
        if developer {
            observed.program_files = Some((
                component,
                ProgramFiles::Refused(format!(
                    "{name} repair isn't available on a developer install."
                )),
            ));
            return Ok(Some(observed));
        }
        if component == Component::Plexus {
            self.observe_local_mcp(&current, &mut observed);
        }
        match inspect(
            &current,
            target,
            component,
            &self.paths.binary_home,
            &self.inventory,
        ) {
            Ok(mut inspection) => {
                observed
                    .installed_versions
                    .insert(component, inspection.version.clone());
                observed.program_files = Some((
                    component,
                    if inspection.problems.is_empty() {
                        ProgramFiles::Match {
                            version: inspection.version,
                        }
                    } else {
                        ProgramFiles::NeedRepair {
                            version: inspection.version,
                            problems: inspection.problems,
                            download_bytes: inspection.download_bytes,
                        }
                    },
                ));
                self.observe_module_steps(
                    request,
                    &inspection.source.cloned_index()?,
                    &mut observed,
                );
            }
            Err(reason) => {
                observed.program_files = Some((component, ProgramFiles::Refused(reason)))
            }
        }
        Ok(Some(observed))
    }

    pub(super) fn apply_program_repair_plan(
        &mut self,
        plan: &SetupPlan,
        request: &SetupRequest,
    ) -> Result<(), String> {
        use super::super::presentation;

        if let Some(refusal) = plan.blocking_outcome() {
            return Err(refusal.to_string());
        }
        if request.dry_run || plan.mutation_count() == 0 {
            return Ok(());
        }
        let component = request
            .program_check_component()
            .ok_or("No module was selected for repair.")?;
        let name = component.repair_name();
        presentation::working(component, "checking installed files and setup steps");
        let result = self.apply_program_repair(component, plan);
        match result {
            Ok(detail) => {
                if plan.operations.contains(&SetupOperation::InstallLocalMcp) {
                    self.install_local_mcp();
                }
                presentation::done(component, detail);
                Ok(())
            }
            Err(error) => {
                let error = format!("{name}: {error}");
                presentation::important(&error);
                presentation::failed(component, &error);
                Err(error)
            }
        }
    }

    fn apply_program_repair(
        &mut self,
        component: Component,
        plan: &SetupPlan,
    ) -> Result<&'static str, String> {
        if !observe_runtime_status(self.platform, &mut self.runner)?.live {
            return Err("Start the CortexKit service with `ck stack start` first.".into());
        }
        if !(cfg!(feature = "test-support") && env::var_os("CK_TEST_SETUP_CONTROL_OK").is_some()) {
            if let Some(control) = &self.module_control {
                control.authorize_after_first_start()?;
            }
        }
        let mut repair = None;
        if let Some(version) = plan
            .operations
            .iter()
            .find_map(|operation| match operation {
                SetupOperation::RepairProgramFiles { version, .. } => Some(version),
                _ => None,
            })
        {
            let target = self.artifacts.target();
            let current = self.artifacts.loaded_index()?;
            let mut inspection = inspect(
                current,
                target,
                component,
                &self.paths.binary_home,
                &self.inventory,
            )?;
            if &inspection.version != version {
                return Err(
                    "The installed release changed during setup; run the command again.".into(),
                );
            }
            // Verify every archive before stopping anything. Repair uses the
            // complete installed release, not a mix of old and new programs.
            for program in &inspection.programs {
                let candidate =
                    inspection
                        .source
                        .prefetch_program(component, program.binary, true)?;
                if let Some(expected) = &program.expected {
                    if &components::digest_file(&candidate.candidate)? != expected {
                        return Err(format!(
                            "{} doesn't match its installed release receipt.",
                            components::display_home_path(&program.path)
                        ));
                    }
                }
            }
            repair = Some(inspection);
        }
        self.inventory.start_transaction()?;
        let result = self.apply_repair_transaction(component, plan, repair.as_mut());
        let mut recovery = SystemRecovery {
            module_control: self.module_control.clone(),
            lifecycle: Default::default(),
            executable: &self.executable,
            connection: None,
            platform: self.platform,
            paths: &self.paths.runtime_paths,
            runner: &mut self.runner,
        };
        match result {
            Ok(detail) => {
                self.inventory.commit_transaction(&mut recovery)?;
                if let Some(inspection) = &repair {
                    for program in &inspection.programs {
                        super::super::presentation::important(format!(
                            "{}: put back {} from release {}.",
                            component.repair_name(),
                            components::display_home_path(&program.path),
                            inspection.version
                        ));
                    }
                    if cuda_bundle::applies(
                        component,
                        inspection.source.target(),
                        cuda_bundle::WORKER,
                    ) && nvidia_driver::present()
                    {
                        for path in
                            cuda_bundle::owned_paths(&self.paths.binary_home, &self.inventory)?
                        {
                            super::super::presentation::important(format!(
                                "{}: put back {} from release {}.",
                                component.repair_name(),
                                components::display_home_path(&path),
                                inspection.version
                            ));
                        }
                    }
                }
                for operation in &plan.operations {
                    if matches!(operation, SetupOperation::EnsureCerebellumExtension { .. }) {
                        if let Err(error) = self.apply_module_step_with_mode(operation, true) {
                            super::super::presentation::important(format!(
                                "{}: Chrome extension not repaired: {error}",
                                component.repair_name()
                            ));
                        }
                    }
                }
                Ok(detail)
            }
            Err(error) => match self.inventory.undo_transaction(&mut recovery) {
                Ok(()) => Err(format!("{error} Setup rolled back its file changes.")),
                Err(undo) => Err(format!("{error}; install recovery stopped: {undo}")),
            },
        }
    }

    fn apply_repair_transaction(
        &mut self,
        component: Component,
        plan: &SetupPlan,
        repair: Option<&mut Inspection>,
    ) -> Result<&'static str, String> {
        let module = component
            .module_id()
            .ok_or("Only supervised modules can be repaired.")?;
        let activation = if let Some(inspection) = repair {
            let primary = inspection
                .programs
                .first()
                .ok_or("The installed release has no programs.")?;
            let candidate = inspection
                .source
                .prefetch_program(component, primary.binary, true)?;
            let build = Build::Image {
                sha256: components::digest_file(&candidate.candidate)?,
            };
            let activation = self.stop_for_program_repair(module, primary, build)?;
            self.place_repair_programs(component, inspection)?;
            activation.map(|index| (index, primary_path(inspection)))
        } else {
            None
        };
        for operation in plan.operations.iter().filter(|operation| {
            operation.is_module_ensure()
                && !matches!(operation, SetupOperation::EnsureCerebellumExtension { .. })
        }) {
            self.apply_module_step_with_mode(operation, true)?;
        }
        if let Some((index, path)) = activation {
            self.start_repaired_module(module, &path, index)?;
            validation::validate_selected(
                &mut CkValidator {
                    executable: &self.executable,
                    connection: self
                        .module_control
                        .as_ref()
                        .and_then(super::super::ModuleControl::connection)
                        .as_deref(),
                },
                &[component],
                false,
            )?;
            Ok("repaired and healthy")
        } else if plan
            .operations
            .iter()
            .any(|op| matches!(op, SetupOperation::RepairProgramFiles { .. }))
        {
            Ok("repaired; left stopped, as you set it")
        } else {
            Ok("program files match the installed release; setup steps checked")
        }
    }

    fn stop_for_program_repair(
        &mut self,
        module: &str,
        primary: &CheckedProgram,
        build: Build,
    ) -> Result<Option<usize>, String> {
        use activation::{Intent, Prior};

        let mut recovery = SystemRecovery {
            module_control: self.module_control.clone(),
            lifecycle: Default::default(),
            executable: &self.executable,
            connection: None,
            platform: self.platform,
            paths: &self.paths.runtime_paths,
            runner: &mut self.runner,
        };
        let mut control = recovery.control(&primary.path, None);
        let intent = control.intent(Some(module))?;
        match intent {
            Some(Intent::Module { enabled: false })
                if control.same_process(Some(module), None)? =>
            {
                return Ok(None)
            }
            Some(Intent::Module { enabled: false }) => {
                return Err("The disabled module is still running; retry after it exits.".into())
            }
            Some(Intent::Module { enabled: true }) => {}
            _ => return Err(
                "The CortexKit service isn't supervising this module; check its settings before repairing."
                    .into(),
            ),
        }
        // A removed or modified executable cannot prove the identity of the
        // previous image. On rollback restore its files and enabled intent,
        // but do not require a damaged image to come up healthy.
        let live = if primary.matches {
            control.live(Some(module))?
        } else {
            None
        };
        let journal = self
            .inventory
            .transaction()
            .expect("repair transaction")
            .journal();
        let index = activation::prepare_with_before(
            journal,
            &primary.path,
            Some(module),
            Prior::module(live, true),
            Some(build),
        )?;
        stop_module_and_wait(&mut control, module, RESTART_COMPLETION_TIMEOUT)?;
        Ok(Some(index))
    }

    fn start_repaired_module(
        &mut self,
        module: &str,
        path: &Path,
        index: usize,
    ) -> Result<(), String> {
        let mut recovery = SystemRecovery {
            module_control: self.module_control.clone(),
            lifecycle: Default::default(),
            executable: &self.executable,
            connection: None,
            platform: self.platform,
            paths: &self.paths.runtime_paths,
            runner: &mut self.runner,
        };
        let mut control = recovery.control(path, None);
        let journal = self
            .inventory
            .transaction()
            .expect("repair transaction")
            .journal();
        control.start(Some(module))?;
        activation::wait_verified(journal.step(index), &mut control)?;
        journal.done_with_build(index, control.reported_module_build(module))
    }

    fn place_repair_programs(
        &mut self,
        component: Component,
        inspection: &mut Inspection,
    ) -> Result<(), String> {
        let source = &mut inspection.source;
        let formats = super::super::release_stores::ReleaseFormats {
            stores: Some(source.store_formats(component)?),
            named: source.named_formats(component)?,
        };
        for program in &inspection.programs {
            let acceptance = source.acceptance(component, program.binary)?;
            let digests = source.repair_recorded(
                component,
                program.binary,
                &program.path,
                &mut self.inventory,
            )?;
            source.verify(&program.path, &acceptance)?;
            let mut owned = false;
            for kind in OWNED_BINARY_KINDS {
                if self.inventory.owns_path(kind, &program.path) {
                    owned = true;
                    for (field, value) in [
                        ("sha256", digests.binary_sha256.as_str()),
                        ("archive_sha256", digests.archive_sha256.as_str()),
                    ] {
                        self.inventory.update_owned_string(
                            kind,
                            &program.path,
                            field,
                            value.into(),
                        )?;
                    }
                    self.inventory.update_owned_field(
                        kind,
                        &program.path,
                        app_bundle::TREE_DIGEST,
                        app_bundle::placed_tree(&program.path)?.map(Value::String),
                    )?;
                }
            }
            if !owned {
                components::record_placement(
                    component,
                    program.binary,
                    &program.path,
                    digests,
                    &formats,
                    Some(&inspection.version),
                    &mut self.inventory,
                )?;
            }
        }
        super::super::cli_faces::place(
            component,
            &self.paths.binary_home,
            inspection.programs[0].binary,
            &mut self.inventory,
        )
    }
}

fn primary_path(inspection: &Inspection) -> PathBuf {
    inspection.programs[0].path.clone()
}
