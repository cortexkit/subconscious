use std::{
    collections::BTreeSet,
    fs, io,
    path::{Path, PathBuf},
};

use serde::Deserialize;
use serde_json::{Map, Value};

use super::{components, inventory::Inventory, presentation, Component};

const KIND: &str = "managed-link";
const DECLARED_BY: &str = "cli_face_declared_by";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Face {
    name: String,
    binary: String,
}

fn valid_name(name: &str) -> bool {
    !name.starts_with("ck-")
        && name.split('-').all(|segment| {
            !segment.is_empty()
                && segment
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
        })
}

pub(super) fn place(
    component: Component,
    binary_home: &Path,
    module: &str,
    inventory: &mut Inventory,
) -> Result<(), String> {
    let subject = components::desired_binary_path(binary_home, module);
    let Ok(output) = components::run_probe_tolerating_text_busy(
        &subject,
        "--manifest",
        components::ProbeSubject::PlacedBySetup,
    ) else {
        return Ok(());
    };
    if !output.status.success() {
        return Ok(());
    }
    // Older programs need not answer this probe or declare command names.
    let Ok(manifest) = serde_json::from_slice::<Value>(&output.stdout) else {
        return Ok(());
    };
    let Some(faces) = manifest
        .get("manifest")
        .and_then(|inner| inner.get("cli_faces"))
        .or_else(|| manifest.get("cli_faces"))
    else {
        return Ok(());
    };
    let faces = serde_json::from_value::<Vec<Face>>(faces.clone()).map_err(|error| {
        presentation::log(format!("{} --manifest: {error}", subject.display()));
        "The module's list of command names is invalid. See the setup log.".to_owned()
    })?;

    let mut names = BTreeSet::new();
    for face in faces {
        if !valid_name(&face.name) || !names.insert(face.name.clone()) {
            presentation::log(format!(
                "{} declares invalid or duplicate command name {:?}",
                subject.display(),
                face.name
            ));
            return Err("The module's list of command names is invalid. See the setup log.".into());
        }
        let Some(target) = face_target(component, binary_home, module, &face.binary, inventory)
        else {
            presentation::log(format!(
                "{} declares command {:?} for a binary it does not own: {:?}",
                subject.display(),
                face.name,
                face.binary
            ));
            return Err(
                "A command points outside the module's installed files. See the setup log.".into(),
            );
        };
        let link = binary_home.join(components::platform_binary(&format!("ck-{}", face.name)));
        if link != target {
            place_face(&subject, &link, &target, inventory)?;
        }
    }
    Ok(())
}

fn face_target(
    component: Component,
    binary_home: &Path,
    module: &str,
    claimed: &str,
    inventory: &Inventory,
) -> Option<PathBuf> {
    components::component_binaries(component)
        .iter()
        .copied()
        // Core packages several independently supervised programs. None owns
        // the others or the daemon's companion programs.
        .filter(|&binary| binary == module || component != Component::Core)
        .find(|&binary| claimed == binary || claimed == components::platform_binary(binary))
        .map(|binary| components::desired_binary_path(binary_home, binary))
        .filter(|target| {
            components::OWNED_BINARY_KINDS
                .iter()
                .any(|kind| inventory.owns_path(kind, target))
                && fs::symlink_metadata(super::app_bundle::program_file(target))
                    .is_ok_and(|metadata| metadata.is_file())
        })
}

fn place_face(
    subject: &Path,
    link: &Path,
    target: &Path,
    inventory: &mut Inventory,
) -> Result<(), String> {
    let refusal = || {
        format!(
            "{} already exists. Move it aside and run the command again.",
            link.display()
        )
    };
    let target = std::path::absolute(target).map_err(|error| error.to_string())?;
    let recorded = inventory.entry_for_path(KIND, link);
    let ours = recorded
        .and_then(|row| row[DECLARED_BY].as_str())
        .is_some_and(|declared_by| Path::new(declared_by) == subject);
    if recorded.is_some() && !ours {
        return Err(refusal());
    }
    let present = match fs::symlink_metadata(link) {
        Ok(metadata) => Some(metadata),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(format!("could not check {}: {error}", link.display())),
    };
    let mut fields = Map::new();
    fields.insert(
        DECLARED_BY.into(),
        Value::String(subject.display().to_string()),
    );
    fields.insert(
        "links_to".into(),
        Value::String(target.display().to_string()),
    );

    #[cfg(unix)]
    {
        if present.is_some() {
            let current = fs::read_link(link).map_err(|_| refusal())?;
            if current == target
                || link
                    .parent()
                    .is_some_and(|dir| dir.join(&current) == target)
            {
                // A matching link already works. Only remove links setup placed.
                return Ok(());
            }
            if !recorded
                .and_then(super::ckni::recorded_symlink_targets)
                .is_some_and(|targets| targets.contains(&current))
            {
                return Err(refusal());
            }
        }
        let transaction = inventory
            .transaction()
            .ok_or("command link needs an install transaction")?;
        super::install_journal::symlink::place(transaction.journal(), link, Some(&target))?;
        fields.insert("mechanism".into(), Value::String("symlink".into()));
    }
    #[cfg(windows)]
    {
        let digest = components::digest_file(&target)?;
        if let Some(metadata) = present {
            if !metadata.is_file() || !ours {
                return Err(refusal());
            }
            let current = components::digest_file(link)?;
            if recorded.and_then(|row| row["sha256"].as_str()) != Some(current.as_str()) {
                return Err(refusal());
            }
            if digest == current {
                return Ok(());
            }
        }
        // Windows cannot rely on permission to create symlinks. A named copy
        // lets ck launch the executable with the command name it expects.
        let transaction = inventory
            .transaction()
            .ok_or("command copy needs an install transaction")?;
        transaction.replace(link, &target)?;
        fields.insert("sha256".into(), Value::String(digest));
        fields.insert("mechanism".into(), Value::String("copy".into()));
    }
    inventory.remove_owned_path(KIND, link);
    inventory.record(KIND, link, fields);
    Ok(())
}

#[cfg(windows)]
pub(super) fn refresh_copies(destination: &Path, inventory: &mut Inventory) -> Result<(), String> {
    // A module may declare a command that runs one of its companion binaries.
    // Refresh that copy when the companion is replaced, not just the module.
    let destination = std::path::absolute(destination).map_err(|error| error.to_string())?;
    for link in inventory.paths_for_kind(KIND) {
        let Some(row) = inventory.entry_for_path(KIND, &link) else {
            continue;
        };
        if row["links_to"].as_str().map(Path::new) == Some(destination.as_path()) {
            if let Some(subject) = row[DECLARED_BY].as_str().map(Path::new).map(Path::to_owned) {
                place_face(&subject, &link, &destination, inventory)?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::setup::{
        install_journal::system::SystemRecovery,
        runtime::{RuntimePaths, RuntimePlatform, SystemCommandRunner},
    };
    use cortexkit_test_support::ScratchDir;

    #[test]
    fn cli_faces_are_owned_and_reverted_with_the_install_transaction() {
        let root = ScratchDir::new("setup-command-face");
        let binary = root.path().join(components::platform_binary("ck-module"));
        let link = root.path().join(components::platform_binary("ck-face"));
        let mut inventory =
            Inventory::read(root.path().join("installer-manifest.json"), "test").unwrap();
        fs::write(&binary, b"module bytes").unwrap();
        inventory.start_transaction().unwrap();
        place_face(&binary, &link, &binary, &mut inventory).unwrap();
        assert!(inventory.owns_path(KIND, &link));
        assert_eq!(fs::read(&link).unwrap(), b"module bytes");
        #[cfg(unix)]
        assert_eq!(fs::read_link(&link).unwrap(), binary);
        inventory
            .undo_transaction(&mut SystemRecovery {
                module_control: None,
                lifecycle: Default::default(),
                executable: &binary,
                connection: None,
                platform: RuntimePlatform::current(),
                paths: &RuntimePaths {
                    definition: root.path().join("service"),
                    daemon: binary.clone(),
                    config_store_root: root.path().to_owned(),
                },
                runner: &mut SystemCommandRunner,
            })
            .unwrap();
        assert!(!inventory.owns_path(KIND, &link));
        assert!(fs::symlink_metadata(&link).is_err_and(|e| e.kind() == io::ErrorKind::NotFound));
    }

    #[test]
    fn cli_faces_do_not_replace_a_command_setup_does_not_own() {
        let root = ScratchDir::new("setup-command-face-conflict");
        let binary = root.path().join(components::platform_binary("ck-module"));
        let link = root.path().join(components::platform_binary("ck-face"));
        let mut inventory =
            Inventory::read(root.path().join("installer-manifest.json"), "test").unwrap();
        fs::write(&binary, b"module bytes").unwrap();
        fs::write(&link, b"user file").unwrap();
        assert!(place_face(&binary, &link, &binary, &mut inventory).is_err());
        assert_eq!(fs::read(&link).unwrap(), b"user file");
        assert!(!inventory.owns_path(KIND, &link));
    }
}
