//! The parts a bare Setup looks after, independently of what it has placed so far.

use std::{
    collections::BTreeSet,
    io,
    path::{Path, PathBuf},
};

use serde_json::{Map, Value};
use subc_os::{open_regular_nofollow, OpenRegularError};

use super::{
    components::{
        component_binaries, installed_components, module_program, needs_closure,
        owned_binary_paths, platform_binary,
    },
    conversion::REQUIRED_COMPONENTS,
    file_modes::SyncedTemporary,
    inventory::Inventory,
    Component,
};

/// Released programs don't offer this yet: installing the parts does not connect
/// a person's apps to CortexKit. Tests run both the offered and unoffered paths.
#[doc(hidden)]
pub const OWN_APPS_RELEASED: bool = false;
pub const OWN_APPS_OFFERED: bool = OWN_APPS_RELEASED || cfg!(any(test, feature = "test-support"));

const SCHEMA: &str = "ck.use/v1";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UseFor {
    Alfonso,
    OwnApps,
    Both,
}

impl UseFor {
    pub fn from_flag(value: &str) -> Option<Self> {
        Some(match value {
            "alfonso" => Self::Alfonso,
            "own-apps" => Self::OwnApps,
            "both" => Self::Both,
            _ => return None,
        })
    }
}

/// Keep unrecognized members so changing one answer doesn't discard another.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UseFile(Map<String, Value>);

pub fn use_path(root: &Path) -> PathBuf {
    root.join("setup").join("use.json")
}

impl UseFile {
    pub fn read(root: &Path) -> Result<Option<Self>, String> {
        let path = use_path(root);
        let file = match open_regular_nofollow(&path) {
            Ok(file) => file,
            Err(OpenRegularError::Io(error)) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(None);
            }
            Err(error) => return Err(format!("Can't read {}: {error}", path.display())),
        };
        let members: Map<String, Value> = serde_json::from_reader(file)
            .map_err(|error| format!("Can't read {}: {error}", path.display()))?;
        let boolean = |key| members.get(key).and_then(Value::as_bool);
        if members.get("schema").and_then(Value::as_str) != Some(SCHEMA)
            || boolean("alfonso").is_none()
            || boolean("own_apps").is_none()
            || (members.contains_key("search_by_meaning") && boolean("search_by_meaning").is_none())
        {
            return Err(format!(
                "Can't read the setup choices in {}.",
                path.display()
            ));
        }
        Ok(Some(Self(members)))
    }

    pub(super) fn write(&self, root: &Path) -> Result<(), String> {
        let path = use_path(root);
        let mut contents = serde_json::to_vec(&self.0).map_err(|error| error.to_string())?;
        contents.push(b'\n');
        SyncedTemporary::write_private(&path, &contents)?
            .replace(&path)
            .map_err(|error| format!("Can't save {}: {error}", path.display()))
    }

    pub fn with_use(mut self, answer: UseFor) -> Self {
        self.0.insert("schema".into(), SCHEMA.into());
        self.0
            .insert("alfonso".into(), (answer != UseFor::OwnApps).into());
        self.0
            .insert("own_apps".into(), (answer != UseFor::Alfonso).into());
        self
    }

    pub(super) fn own_apps_only(&self) -> bool {
        self.0.get("alfonso") == Some(&Value::Bool(false))
            && self.0.get("own_apps") == Some(&Value::Bool(true))
    }

    #[doc(hidden)]
    pub fn own_apps(&self) -> bool {
        self.0.get("own_apps") == Some(&Value::Bool(true))
    }

    pub fn search_by_meaning(&self) -> Option<bool> {
        self.0.get("search_by_meaning").and_then(Value::as_bool)
    }

    pub fn with_search(mut self, search: bool) -> Self {
        self.0.insert("search_by_meaning".into(), search.into());
        self
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstallationParts {
    components: BTreeSet<Component>,
    own_apps_only: bool,
    has_alfonso: bool,
    chose_alfonso: bool,
    first_install: bool,
}

impl InstallationParts {
    pub fn own_apps_only(&self) -> bool {
        self.own_apps_only
    }

    pub fn has_alfonso(&self) -> bool {
        self.has_alfonso
    }

    pub fn chose_alfonso(&self) -> bool {
        self.chose_alfonso
    }

    pub fn first_install(&self) -> bool {
        self.first_install
    }

    pub fn components(&self) -> impl Iterator<Item = Component> + '_ {
        self.components.iter().copied()
    }

    pub fn includes(&self, component: Component) -> bool {
        self.components.contains(&component)
    }
}

/// An inventory record still counts when a program is missing from disk. In
/// particular, losing a program must not let Setup switch to the smaller set.
fn records(owned: &[PathBuf], binary: &str) -> bool {
    owned
        .iter()
        .any(|path| path.file_name().is_some_and(|file| file == binary))
}

pub(super) fn installation_parts(
    file: Option<&UseFile>,
    inventory: &Inventory,
) -> InstallationParts {
    use Component::*;

    let owned = owned_binary_paths(inventory);
    let has = |binary| records(&owned, &platform_binary(binary));
    let has_alfonso = records(&owned, super::desktop::PROGRAM)
        || [Prefrontal, Broca]
            .into_iter()
            .filter_map(module_program)
            .any(has);
    let first_install = !has_alfonso
        && !has("ck-subc")
        && !has("ck-auth")
        && !Component::ALL
            .into_iter()
            .filter_map(module_program)
            .any(has);
    let own_apps_only = !has_alfonso && file.is_some_and(UseFile::own_apps_only);
    let chose_alfonso = file.is_some_and(|file| file.0.get("alfonso") == Some(&Value::Bool(true)));
    // An optional part stays with a computer that has it, and never comes unasked.
    let chosen = Component::ALL
        .into_iter()
        .filter(|part| part.is_optional() && module_program(*part).is_some_and(has));
    let mut components: BTreeSet<_> = if own_apps_only {
        let engine = (has("ck-synapse") || file.and_then(UseFile::search_by_meaning) == Some(true))
            .then_some(Synapse);
        needs_closure(
            REQUIRED_COMPONENTS
                .into_iter()
                .chain([Aft, Mc, Thalamus, Striatum, Entorhinal])
                .chain(engine),
        )
    } else {
        Component::default_components().collect()
    };
    components.extend(chosen);
    InstallationParts {
        components,
        own_apps_only,
        has_alfonso,
        chose_alfonso,
        first_install,
    }
}

/// Missing parts of a small installation, not uninstalled parts of the full
/// catalog or parts with no program on this platform.
pub fn missing_small_parts(root: &Path) -> Result<Vec<Component>, String> {
    if !OWN_APPS_OFFERED {
        return Ok(Vec::new());
    }
    let Some(file) = UseFile::read(root)? else {
        return Ok(Vec::new());
    };
    let inventory = Inventory::load_snapshot(
        root.join("installer-manifest.json"),
        &super::PlatformObservation::current().to_string(),
    )?;
    let parts = installation_parts(Some(&file), &inventory);
    if !parts.own_apps_only() {
        return Ok(Vec::new());
    }
    let installed = installed_components(&inventory);
    Ok(parts
        .components()
        .filter(|part| !component_binaries(*part).is_empty() && !installed.contains(part))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::setup::{
        conversion::selected_components, plan_setup, presentation, AlphaTarget,
        PlatformObservation, SetupObserved, SetupRequest,
    };
    use cortexkit_test_support::ScratchDir;
    use std::fs;

    fn inventory(root: &Path) -> Inventory {
        Inventory::empty(root.join("installer-manifest.json"), "test")
    }

    #[test]
    fn setup_use_second_bare_setup_keeps_the_small_installation_and_its_bus() {
        use Component::*;

        let root = ScratchDir::new("setup-use-reopen");
        UseFile::default()
            .with_use(UseFor::OwnApps)
            .write(root.path())
            .unwrap();
        let mut inventory = inventory(root.path());
        inventory.record(
            "managed-binary",
            &root.join(platform_binary("ck-subc")),
            Map::new(),
        );
        let mut observed = SetupObserved::unconfigured_current_host();
        observed.platform = PlatformObservation::Supported(AlphaTarget::LinuxX64);
        let floor = crate::setup::planner::SETUP_VAULT_FLOOR;
        observed.claustrum_release = Some((format!("claustrum-v{floor}"), floor.parse().ok()));
        let expected = [
            Core, Aft, Mc, Claustrum, Account, Fusiform, Entorhinal, Striatum, Thalamus,
        ];
        let mut request = SetupRequest::install(Vec::new());
        let stored = UseFile::read(root.path()).unwrap().unwrap();
        request.installation_parts = Some(installation_parts(Some(&stored), &inventory));

        assert_eq!(
            selected_components(&request)
                .into_iter()
                .collect::<Vec<_>>(),
            expected
        );
        let plan = plan_setup(&observed, &request);
        assert!(
            plan.is_authorized() && plan.configures_message_bus(),
            "{}",
            plan.render()
        );
        assert_eq!(
            presentation::parts(&observed, &plan, &request, &Default::default())
                .into_iter()
                .map(|part| part.component)
                .collect::<Vec<_>>(),
            expected
        );
        assert!(!request.installation_parts.as_ref().unwrap().first_install());

        let both = stored.with_use(UseFor::Both);
        request.installation_parts = Some(installation_parts(Some(&both), &inventory));
        let selected = selected_components(&request);
        assert!(selected.contains(&Broca) && selected.contains(&Prefrontal));
    }

    #[test]
    fn setup_use_inventory_takes_precedence_over_the_small_choice_and_a_no_for_search() {
        use Component::*;

        let root = ScratchDir::new("setup-use-inventory");
        let choice = UseFile::default().with_use(UseFor::OwnApps);
        for binary in [
            super::super::desktop::PROGRAM.to_owned(),
            platform_binary("ck-prefrontal"),
            platform_binary("ck-broca"),
        ] {
            let mut inventory = inventory(root.path());
            inventory.record("binary-placement", &root.join(binary), Map::new());
            let parts = installation_parts(Some(&choice), &inventory);
            assert!(parts.has_alfonso());
            assert!(parts.components().eq(Component::default_components()));

            inventory.record(
                "managed-binary",
                &root.join(platform_binary("ck-motor")),
                Map::new(),
            );
            let parts = installation_parts(Some(&choice), &inventory);
            assert!(parts.includes(Motor) && !parts.includes(Wernicke));

            inventory.record(
                "managed-binary",
                &root.join(platform_binary("ck-wernicke")),
                Map::new(),
            );
            let parts = installation_parts(Some(&choice), &inventory);
            assert!(parts.components().eq(Component::ALL));
        }
        let mut inventory = inventory(root.path());
        let no = choice.clone().with_search(false);
        let yes = choice.with_search(true);
        assert!(!installation_parts(Some(&no), &inventory).includes(Synapse));
        assert!(installation_parts(Some(&yes), &inventory).includes(Synapse));
        inventory.record(
            "managed-binary",
            &root.join(platform_binary("ck-synapse")),
            Map::new(),
        );
        let parts = installation_parts(Some(&no), &inventory);
        assert!(parts.own_apps_only() && parts.includes(Synapse));
    }

    #[test]
    fn setup_use_saving_preserves_unknown_members_in_an_owner_only_file() {
        let root = ScratchDir::new("setup-use-private");
        let path = use_path(root.path());
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            r#"{"schema":"ck.use/v1","alfonso":true,"own_apps":false,"label":"Projekt Größe"}"#,
        )
        .unwrap();
        UseFile::read(root.path())
            .unwrap()
            .unwrap()
            .with_use(UseFor::Both)
            .write(root.path())
            .unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&fs::read(&path).unwrap()).unwrap(),
            serde_json::json!({
                "schema": "ck.use/v1", "alfonso": true, "own_apps": true, "label": "Projekt Größe",
            })
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        #[cfg(windows)]
        subc_os::windows_acl::verify_owner_only(&fs::File::open(&path).unwrap()).unwrap();
    }
}
