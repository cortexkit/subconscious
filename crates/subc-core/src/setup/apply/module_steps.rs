use super::super::release_index::ReleaseIndex;
use super::{broca, components, extension, settings, vault, SetupBackend};
use crate::{
    cli_output::println,
    setup::{
        model::{
            Component, ComponentState, PlatformObservation, SetupObserved, SetupOperation,
            SetupRequest,
        },
        planner::SetupPlan,
        plexus_catalog,
        runtime::{CommandResult, RuntimePlatform},
    },
};
use serde_json::Value;
use std::path::{Path, PathBuf};

const EXTENSION_UPGRADE: &str = "run ck upgrade, then ck setup, to refresh the Chrome extension";
pub(in crate::setup) const CHROME_NEVER_OPENED: &str = "A Fonso can't use your own Chrome yet: open Google Chrome once. CortexKit does the rest by itself after that.";
const MAC_CHROME: &str = "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome";

/// The sentence for a person when `--register` failed. The host refuses to write
/// through a symbolic link, which tools that manage settings files often put in
/// the way, for example. The module works on without it, and so does Setup.
pub(super) fn registration_problem(result: &Result<CommandResult, String>) -> Option<String> {
    let line = match result {
        Ok(result) if result.exit_code == Some(0) => return None,
        Ok(result) => [&result.stderr, &result.stdout]
            .into_iter()
            .flat_map(|text| text.lines())
            .map(str::trim)
            .find(|line| !line.is_empty())
            .map_or_else(
                || {
                    format!(
                        "{} --register failed{}",
                        components::NATIVE_HOST,
                        vault::exit_description(result)
                    )
                },
                str::to_owned,
            ),
        Err(error) => error.clone(),
    };
    Some(format!("A Fonso can't use your own Chrome yet: {line}"))
}

/// What the text that names the extension's folder adds on macOS, the only
/// system that asks the person to allow these.
pub(in crate::setup) fn mac_permissions(macos: bool) -> &'static str {
    if macos {
        "; macOS permissions: Accessibility, Screen Recording and Input Monitoring"
    } else {
        ""
    }
}

/// What the macOS native host would meet when it registers.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum MacChrome {
    Missing,
    /// Chrome makes its folder in the person's Library when it's opened for the
    /// first time. macOS lets no other program create it: an attempt fails, and
    /// tells the person that `ck` was blocked.
    NeverOpened,
    Ready,
}

pub(super) fn mac_chrome(program: &std::path::Path, home: &std::path::Path) -> MacChrome {
    if !program.is_file() {
        MacChrome::Missing
    } else if home
        .join("Library/Application Support/Google/Chrome")
        .is_dir()
    {
        MacChrome::Ready
    } else {
        MacChrome::NeverOpened
    }
}

pub(in crate::setup) enum ChromeRegistration {
    Done,
    Skipped,
    NeedsAttention(String),
}

pub(in crate::setup) fn register_chrome_host(
    platform: RuntimePlatform,
    binary_home: &Path,
    runner: &mut dyn crate::setup::runtime::CommandRunner,
) -> Result<ChromeRegistration, String> {
    // On macOS Chrome must make its own directory first. Elsewhere the host
    // can register in advance, so that a later Chrome install finds it.
    if platform == RuntimePlatform::Macos {
        match mac_chrome(Path::new(MAC_CHROME), &super::user_home()?) {
            MacChrome::Missing => return Ok(ChromeRegistration::Skipped),
            MacChrome::NeverOpened => {
                return Ok(ChromeRegistration::NeedsAttention(
                    CHROME_NEVER_OPENED.into(),
                ));
            }
            MacChrome::Ready => {}
        }
    }
    let host = components::desired_binary_path(binary_home, components::NATIVE_HOST);
    let result = runner.run(&host.to_string_lossy(), &["--register".into()]);
    Ok(match registration_problem(&result) {
        None => ChromeRegistration::Done,
        Some(sentence) => ChromeRegistration::NeedsAttention(sentence),
    })
}

impl SetupBackend {
    fn auth_program(&self) -> PathBuf {
        self.paths
            .binary_home
            .join(if self.platform == RuntimePlatform::Windows {
                "ck-auth.exe"
            } else {
                "ck-auth"
            })
    }

    pub(super) fn observe_module_steps(
        &mut self,
        request: &SetupRequest,
        index: &ReleaseIndex,
        observed: &mut SetupObserved,
    ) {
        // This first pass establishes whether a component will be kept and
        // whether setup must bootstrap the vault before a key can be observed.
        let eligible = super::super::planner::plan_setup(observed, request);
        let vault_observable = observed.component_state(Component::Claustrum)
            == ComponentState::Correct
            && !eligible
                .operations
                .iter()
                .any(|step| matches!(step, SetupOperation::BootstrapClaustrum { .. }));
        for &component in &eligible.validation {
            match self.module_steps(component, index, observed, &eligible, vault_observable) {
                Ok((steps, notes)) => {
                    if !steps.is_empty() {
                        observed.module_steps.insert(component, steps);
                    }
                    if !notes.is_empty() {
                        observed.module_notes.insert(component, notes);
                    }
                }
                Err(reason) => {
                    observed
                        .configuration_refusals
                        .entry(component)
                        .or_insert(reason);
                }
            }
        }
    }

    fn module_steps(
        &mut self,
        component: Component,
        index: &ReleaseIndex,
        observed: &SetupObserved,
        eligible: &SetupPlan,
        vault_observable: bool,
    ) -> Result<(Vec<SetupOperation>, Vec<String>), String> {
        let mut steps = Vec::new();
        let mut notes = Vec::new();
        let path = self
            .paths
            .config_path
            .with_file_name(format!("{}.jsonc", component.label()));
        if component == Component::Broca {
            let program = self.auth_program();
            let mut auth = vault::Auth {
                program: &program,
                runner: &mut *self.runner,
                wait: std::thread::sleep,
            };
            let observation = broca::observe(
                &path,
                &self.inventory,
                vault_observable.then_some(&mut auth),
            )?;
            steps.push(SetupOperation::EnsureBrocaKey {
                path: path.clone(),
                observation,
            });
        }
        if !vault::component_grants(component).is_empty() {
            steps.push(SetupOperation::GrantComponentVault { component });
        }
        let registers_host =
            component == Component::Cerebellum && self.registers_native_host(index, observed);
        if registers_host && self.platform == RuntimePlatform::Macos {
            steps.push(SetupOperation::RegisterCerebellumNativeHost);
        }
        let settings = match component {
            Component::Cerebellum => settings::plan(&path, &self.inventory)?,
            _ => settings::Plan::Skip,
        };
        match settings {
            settings::Plan::Write => {
                steps.push(SetupOperation::WriteModuleSettings { component, path })
            }
            settings::Plan::Note(note) => notes.push(note),
            settings::Plan::Skip => {}
        }
        if component == Component::Cerebellum {
            let paths = extension::Paths::new(&self.paths.data_dir);
            if let Some(step) =
                self.extension_step(&paths, eligible, index, observed, &mut notes)?
            {
                steps.push(step);
            }
        }
        if registers_host && self.platform != RuntimePlatform::Macos {
            steps.push(SetupOperation::RegisterCerebellumNativeHost);
        }
        if component == Component::Plexus {
            if let Some(step) = self.plexus_catalog_step(eligible, index, observed, &mut notes)? {
                steps.insert(0, step);
            }
        }
        Ok((steps, notes))
    }

    /// Whether this setup ends with a native host that Chrome can be told about.
    fn registers_native_host(&self, index: &ReleaseIndex, observed: &SetupObserved) -> bool {
        let component = Component::Cerebellum;
        // Setup doesn't add a missing host to a module of another release.
        if observed
            .partial_installs
            .get(&component)
            .is_some_and(|partial| !partial.module_matches_release)
        {
            return false;
        }
        // macOS requires the host. Elsewhere a release may come without it.
        self.platform == RuntimePlatform::Macos
            || matches!(observed.platform, PlatformObservation::Supported(target) if index
                .components
                .get(component.label())
                .and_then(|entry| entry.assets.get(target.label()))
                .is_some_and(|assets| assets.contains_key(components::NATIVE_HOST)))
    }

    fn plexus_catalog_step(
        &self,
        eligible: &SetupPlan,
        index: &ReleaseIndex,
        observed: &SetupObserved,
        notes: &mut Vec<String>,
    ) -> Result<Option<SetupOperation>, String> {
        let PlatformObservation::Supported(target) = observed.platform else {
            return Ok(None);
        };
        let component = Component::Plexus;
        let Some(assets) = index
            .components
            .get(component.label())
            .and_then(|entry| entry.assets.get(target.label()))
        else {
            return Ok(None);
        };
        let Some(zip) = assets.get(plexus_catalog::ASSET) else {
            return Ok(None);
        };
        let path = plexus_catalog::path(&self.paths.data_dir);
        let checking = eligible.checks_program_files();
        let refresh =
            plexus_catalog::setup_needs_catalog(&path, &self.inventory, &zip.sha256, checking)?;
        if !refresh {
            return Ok(None);
        }
        let places_binaries = eligible
            .operations
            .contains(&SetupOperation::InstallComponent { component })
            || eligible
                .operations
                .iter()
                .any(|op| matches!(op, SetupOperation::RepairProgramFiles { .. }));
        for &binary in components::component_binaries_for_target(component, target) {
            if checking && !assets.contains_key(binary) {
                continue;
            }
            let destination = self
                .paths
                .binary_home
                .join(components::platform_binary(binary));
            let owned = components::OWNED_BINARY_KINDS
                .iter()
                .find_map(|kind| self.inventory.entry_for_path(kind, &destination));
            let matches = if let Some(row) = owned.filter(|_| destination.is_file()) {
                assets.get(binary).is_some_and(|asset| {
                    row.get("archive_sha256").and_then(Value::as_str) == Some(&asset.sha256)
                })
            } else {
                places_binaries
            };
            if !matches {
                notes.push("run ck upgrade to refresh the Plexus catalog with its programs".into());
                return Ok(None);
            }
        }
        Ok(Some(SetupOperation::EnsurePlexusCatalog {
            path,
            url: zip.url.clone(),
            sha256: zip.sha256.clone(),
        }))
    }

    fn extension_step(
        &self,
        paths: &extension::Paths,
        eligible: &SetupPlan,
        index: &ReleaseIndex,
        observed: &SetupObserved,
        notes: &mut Vec<String>,
    ) -> Result<Option<SetupOperation>, String> {
        let checking = eligible.checks_program_files();
        let component = Component::Cerebellum;
        let PlatformObservation::Supported(target) = observed.platform else {
            return Ok(None);
        };
        let Some(assets) = index
            .components
            .get(component.label())
            .and_then(|entry| entry.assets.get(target.label()))
        else {
            return Ok(None);
        };
        let (Some(program_asset), Some(zip)) =
            (assets.get("ck-cerebellum"), assets.get(extension::ASSET))
        else {
            return Ok(None);
        };
        let program = self
            .paths
            .binary_home
            .join(components::platform_binary("ck-cerebellum"));
        let installed_digest = extension::program_digest(&self.inventory, &program);
        let places_program = !observed.partial_installs.contains_key(&component)
            && eligible
                .operations
                .contains(&SetupOperation::InstallComponent { component })
            || eligible
                .operations
                .iter()
                .any(|op| matches!(op, SetupOperation::RepairProgramFiles { .. }));
        if !places_program && installed_digest != Some(program_asset.sha256.as_str()) {
            notes.push(EXTENSION_UPGRADE.into());
            return Ok(None);
        }
        Ok((if checking {
            extension::plan_repair(paths, &self.inventory, &zip.sha256)?
        } else {
            extension::plan(paths, &self.inventory, &zip.sha256)?
        })
        .then(|| SetupOperation::EnsureCerebellumExtension {
            path: paths.live.clone(),
            url: zip.url.clone(),
            sha256: zip.sha256.clone(),
        }))
    }

    pub(super) fn apply_module_step(&mut self, operation: &SetupOperation) -> Result<(), String> {
        self.apply_module_step_with_mode(operation, false)
    }

    pub(super) fn apply_module_step_with_mode(
        &mut self,
        operation: &SetupOperation,
        checking: bool,
    ) -> Result<(), String> {
        let detail = match operation {
            SetupOperation::WriteModuleSettings {
                component: Component::Cerebellum,
                path,
            } => settings::ensure_cerebellum(path, &mut self.inventory)?,
            SetupOperation::WriteModuleSettings { component, .. } => {
                return Err(format!("no module settings writer for {component}"))
            }
            SetupOperation::EnsureBrocaKey { path, .. } => {
                let program = self.auth_program();
                let mut auth = vault::Auth {
                    program: &program,
                    runner: &mut *self.runner,
                    wait: std::thread::sleep,
                };
                format!(
                    "Broca deployment key: {}",
                    broca::ensure(path, &mut self.inventory, &mut auth)?
                )
            }
            SetupOperation::GrantComponentVault { component } => {
                let program = self.auth_program();
                let mut auth = vault::Auth {
                    program: &program,
                    runner: &mut *self.runner,
                    wait: std::thread::sleep,
                };
                let changed = auth.ensure_component(*component)?
                    | broca::share_keys_with(&mut auth, *component)?;
                let steps = self.component_steps.entry(*component).or_default();
                steps.component_grants_changed |= changed;
                if *component == Component::Plexus {
                    steps.plexus_maintenance_changed |= changed;
                }
                let name = if checking {
                    component.repair_name().to_owned()
                } else {
                    component.to_string()
                };
                format!("{name} vault grants: {}", vault::report(changed))
            }
            SetupOperation::RegisterCerebellumNativeHost => {
                match register_chrome_host(
                    self.platform,
                    &self.paths.binary_home,
                    &mut *self.runner,
                )? {
                    ChromeRegistration::NeedsAttention(sentence) => {
                        // The service tries it again later because of this note.
                        let paths = extension::Paths::new(&self.paths.data_dir);
                        if let Err(error) =
                            extension::record_refresh(&paths, &mut self.inventory, Some(&sentence))
                        {
                            tracing::debug!(%error, "could not note the open Chrome registration");
                        }
                        super::super::presentation::important(sentence);
                        return Ok(());
                    }
                    result => {
                        let paths = extension::Paths::new(&self.paths.data_dir);
                        if let Err(error) =
                            extension::record_refresh(&paths, &mut self.inventory, None)
                        {
                            tracing::debug!(%error, "could not clear the Chrome registration note");
                        }
                        if matches!(result, ChromeRegistration::Done) {
                            "Chrome native messaging: ensured".into()
                        } else {
                            "Chrome native messaging skipped: Google Chrome not found".into()
                        }
                    }
                }
            }
            SetupOperation::EnsureCerebellumExtension { path, url, sha256 } => {
                let paths = extension::Paths::new(&self.paths.data_dir);
                if &paths.live != path {
                    return Err("refusal: Chrome extension step does not match this host".into());
                }
                let addresses = self.artifacts.auxiliary_addresses(
                    Component::Cerebellum,
                    extension::ASSET,
                    url,
                    sha256,
                );
                let changed =
                    extension::ensure(&paths, &mut self.inventory, addresses, sha256, checking)?;
                let program =
                    components::desired_binary_path(&self.paths.binary_home, "ck-cerebellum");
                if let Some(digest) =
                    extension::program_digest(&self.inventory, &program).map(str::to_owned)
                {
                    extension::bind_program(&paths, &mut self.inventory, &digest)?;
                }
                format!(
                    "Chrome extension at {}: {}. Load this folder in chrome://extensions with Developer mode on{}.",
                    path.display(),
                    vault::report(changed),
                    mac_permissions(self.platform == RuntimePlatform::Macos)
                )
            }
            SetupOperation::EnsurePlexusCatalog { path, url, sha256 } => {
                if *path != plexus_catalog::path(&self.paths.data_dir) {
                    return Err("refusal: Plexus catalog step does not match this host".into());
                }
                let addresses = self.artifacts.auxiliary_addresses(
                    Component::Plexus,
                    plexus_catalog::ASSET,
                    url,
                    sha256,
                );
                let changed = plexus_catalog::ensure_for_setup(
                    path,
                    &mut self.inventory,
                    addresses,
                    sha256,
                    checking,
                )?;
                if checking {
                    format!(
                        "{} service catalog at {}: {}",
                        Component::Plexus.repair_name(),
                        path.display(),
                        vault::report(changed)
                    )
                } else {
                    format!("placed the Plexus catalog at {}", path.display())
                }
            }
            _ => unreachable!("non-ensure step passed to module executor"),
        };
        if checking {
            super::super::presentation::important(detail);
        } else {
            println!("  {detail}");
        }
        Ok(())
    }
}

pub(super) fn refusal_remedy(plan: &SetupPlan, failed: Component, reason: &str) -> String {
    let survivors = plan
        .validation
        .iter()
        .copied()
        .filter(|&component| {
            component != Component::Core && component != failed && !needs(component, failed)
        })
        .collect::<Vec<_>>();
    let roots = survivors
        .iter()
        .copied()
        .filter(|&component| {
            !survivors
                .iter()
                .copied()
                .any(|other| other != component && needs(other, component))
        })
        .map(Component::label)
        .collect::<Vec<_>>();
    if roots.is_empty() {
        format!("{failed}: {reason}. No remaining optional components to retry; rerun the same ck setup command after fixing the reason above.")
    } else {
        format!(
            "{failed}: {reason}\nRetry the remaining components: ck setup --with {}",
            roots.join(",")
        )
    }
}

fn needs(component: Component, target: Component) -> bool {
    components::component_needs(component)
        .iter()
        .any(|&need| need == target || needs(need, target))
}
