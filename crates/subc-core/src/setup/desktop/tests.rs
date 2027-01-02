use super::*;
use crate::setup::{
    components::{component_binaries_for_target, observe_unowned_binaries},
    install_journal::system::SystemRecovery,
    install_lock::{InstallHold, WAIT},
    model::{
        ComponentState, PlanOutcome, PlatformObservation, ReleaseAvailability, SetupObserved,
        SetupOperation, SetupRequest, UnownedBinary, UpgradeOperation,
    },
    planner::{plan_setup, plan_upgrade},
    release_index::fetch_index_with_verifying_key,
    runtime::{self, RuntimePlatform, SystemCommandRunner},
    update_cache::{CachedRelease, UpdateMetadata, UPDATE_CACHE_FORMAT_VERSION},
    upgrade::{
        discover_current_upgrade_targets, observed_upgrade_targets, SystemUpgradeBackend,
        UpgradeOutput,
    },
    upgrade_executor::execute_upgrade,
};
use base64::Engine as _;
use cortexkit_release_index::{
    linux::{current_generation, current_path, read_kept_pair, LinuxPaths, LINUX_APP_ID},
    verify_and_parse_with_key,
};
use cortexkit_test_support::ScratchDir;
use ed25519_dalek::{Signer, SigningKey};
use serde_json::json;
use sha2::Sha256;
use std::{
    io::{Read, Write},
    net::TcpListener,
    os::unix::fs::PermissionsExt as _,
    process::Command,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const PLATFORM: AlphaTarget = if cfg!(target_arch = "aarch64") {
    AlphaTarget::LinuxArm64
} else {
    AlphaTarget::LinuxX64
};
const PAGE_VIEW_HELPER: &str = "alfonso-desktop-page-view";
const PDF_HELPER: &str = "alfonso-desktop-pdf";
const BUS_HELPER: &str = "alfonso-desktop-bus";

fn key() -> SigningKey {
    let seed = base64::engine::general_purpose::STANDARD
        .decode(
            include_str!(
                "../../../../cortexkit-release-index/tests/fixtures/index-signing-seed.b64"
            )
            .trim(),
        )
        .unwrap();
    SigningKey::from_bytes(&seed.try_into().unwrap())
}

fn test_app(marker: &Path, version: &str) -> Vec<u8> {
    format!(
        "#!/bin/sh\ntouch '{}'\nprintf '%s\\n' '{version}'\n",
        marker.display()
    )
    .into_bytes()
}

fn release(
    root: &Path,
    marker: &Path,
    version: &str,
    digest: Option<&str>,
    pdf: bool,
) -> SignedIndex {
    use zip::{write::SimpleFileOptions, ZipWriter};
    let archive = root.join(format!("{version}.zip"));
    let mut zip = ZipWriter::new(fs::File::create(&archive).unwrap());
    for (name, contents) in [
        (LINUX_APP_ID, test_app(marker, version)),
        (
            PAGE_VIEW_HELPER,
            format!("helper for {version}").into_bytes(),
        ),
        (BUS_HELPER, format!("bus helper for {version}").into_bytes()),
    ] {
        zip.start_file(name, SimpleFileOptions::default()).unwrap();
        zip.write_all(&contents).unwrap();
    }
    if pdf {
        zip.start_file(
            PDF_HELPER,
            SimpleFileOptions::default().unix_permissions(0o600),
        )
        .unwrap();
        write!(zip, "PDF helper for {version}").unwrap();
        zip.start_file("alfonso.png", SimpleFileOptions::default())
            .unwrap();
        write!(zip, "icon for {version}").unwrap();
    }
    zip.finish().unwrap();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let mut asset = json!({
        "url": format!("file://{}", archive.display()).replace(' ', "%20"),
        "sha256": files::digest(&archive).unwrap().unwrap(),
        "reports": null,
    });
    if let Some(digest) = digest {
        asset["executable_sha256"] = json!(digest);
    }
    let bytes = serde_json::to_vec_pretty(&json!({
        "schema": 1,
        "channel": "alpha",
        "generated_at_ms": now,
        "components": { LINUX_APP_ID: {
            "version": version,
            "release": format!("v{version}"),
            "assets": { "linux-x64": { LINUX_APP_ID: &asset }, "linux-arm64": { LINUX_APP_ID: &asset } },
        } },
    })).unwrap();
    let key = key();
    let signature = base64::engine::general_purpose::STANDARD.encode(key.sign(&bytes).to_bytes());
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = server.local_addr().unwrap();
    let response_bytes = bytes.clone();
    let header = format!("HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\nX-CortexKit-Signature-Ed25519: {signature}\r\n\r\n", bytes.len());
    let request = std::thread::spawn(move || {
        let (mut client, _) = server.accept().unwrap();
        let _ = client.read(&mut [0; 4096]).unwrap();
        client.write_all(header.as_bytes()).unwrap();
        client.write_all(&response_bytes).unwrap();
    });
    let fetched = fetch_index_with_verifying_key(
        &format!("http://{addr}/index.json"),
        &key.verifying_key().to_bytes(),
        Duration::from_secs(10),
    )
    .unwrap();
    request.join().unwrap();
    assert_eq!((&fetched.bytes, &fetched.signature), (&bytes, &signature));
    fetched
}

fn signed_release(root: &Path, marker: &Path, version: &str, pdf: bool) -> SignedIndex {
    release(
        root,
        marker,
        version,
        Some(&format!("{:x}", Sha256::digest(test_app(marker, version)))),
        pdf,
    )
}

fn setup(paths: &LinuxPaths, index: SignedIndex) -> Result<(), String> {
    crate::setup::SetupBackend::current(paths.ck_path())?
        .apply_desktop_fixture(ReleaseArtifactSource::from_signed_index(index, PLATFORM))
}

fn setup_app_failure(paths: &LinuxPaths, index: SignedIndex) -> String {
    use crate::setup::presentation::{with_test_listener, PartState, SetupEvent};
    use std::sync::{Arc, Mutex};

    let seen = Arc::new(Mutex::new((Vec::new(), false)));
    let listener = seen.clone();
    let result = with_test_listener(
        Arc::new(move |event| match event {
            SetupEvent::Log { line } => listener.lock().unwrap().0.push(line),
            SetupEvent::Part {
                component: crate::setup::Component::AlfonsoDesktop,
                state: PartState::InstallFailed { .. },
            } => listener.lock().unwrap().1 = true,
            _ => {}
        }),
        || setup(paths, index),
    );
    match result {
        Err(error) => error,
        Ok(()) => {
            let (lines, failed) = &*seen.lock().unwrap();
            assert!(*failed, "Setup didn't report the failed app: {lines:?}");
            lines.join("\n")
        }
    }
}

fn assert_helper(manifest: &Path, helper: &Path, expected: &[u8]) {
    assert_eq!(fs::read(helper).unwrap(), expected, "{}", helper.display());
    assert_eq!(
        fs::metadata(helper).unwrap().permissions().mode() & 0o777,
        0o755
    );
    let inventory = Inventory::load(manifest, PLATFORM.label()).unwrap();
    let row = inventory.entry_for_path("managed-binary", helper).unwrap();
    assert_eq!(row["component"], LINUX_APP_ID);
    assert_eq!(row["sha256"], format!("{:x}", Sha256::digest(expected)));
}

fn assert_pair(paths: &LinuxPaths, expected: &SignedIndex) {
    let root = paths.release_index_dir();
    let pair = read_kept_pair(&root).unwrap();
    assert_eq!(
        (&pair.bytes, &pair.signature),
        (&expected.bytes, &expected.signature)
    );
    let index = verify_and_parse_with_key(
        &pair.bytes,
        &pair.signature,
        &key().verifying_key().to_bytes(),
    )
    .unwrap();
    let generation = root.join(current_generation(&root).unwrap());
    assert_eq!(
        fs::metadata(&generation).unwrap().permissions().mode() & 0o777,
        0o700
    );
    for name in ["index.json", "index.json.sig"] {
        assert_eq!(
            fs::metadata(generation.join(name))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }
    assert_eq!(
        index.components[LINUX_APP_ID].assets[PLATFORM.label()][LINUX_APP_ID].executable_sha256,
        files::digest(&paths.app_install_path()).unwrap()
    );
}

/// Run an upgrade to `index`, which only keeps the new version, and place that
/// version.
fn update_app(paths: &LinuxPaths, index: SignedIndex) -> Result<(), String> {
    use crate::setup::waiting_app::Outcome;
    staged_upgrade(paths, index, false)?;
    match crate::setup::waiting_app::place_now() {
        Outcome::Placed(_) => Ok(()),
        Outcome::Failed(_, _, cause) => Err(cause),
        other => panic!("{other:?}"),
    }
}

fn staged_upgrade(paths: &LinuxPaths, index: SignedIndex, backup: bool) -> Result<(), String> {
    let targets = discover_current_upgrade_targets(&paths.ck_path(), None)?;
    assert_eq!(targets.len(), 1);
    let target = targets[0].target;
    assert_eq!(target.component, Component::AlfonsoDesktop);
    assert_eq!(targets[0].destination, paths.app_install_path());
    let metadata = UpdateMetadata {
        format_version: UPDATE_CACHE_FORMAT_VERSION,
        checked_at_unix_secs: 0,
        targets: std::collections::BTreeMap::from([(
            LINUX_APP_ID.to_owned(),
            CachedRelease {
                version: version(&index)?.into(),
                sha256: Some(
                    index.components[LINUX_APP_ID].assets[PLATFORM.label()][LINUX_APP_ID]
                        .sha256
                        .clone(),
                ),
                reports_release_version: true,
            },
        )]),
    };
    let plan = plan_upgrade(&observed_upgrade_targets(
        &metadata,
        &targets,
        Ok(Default::default()),
        Some(&index),
    ));
    let refused = plan.outcomes.iter().find_map(|outcome| match outcome {
        crate::setup::PlanOutcome::TargetRefused { reason, .. } => Some(reason.clone()),
        _ => None,
    });
    if let Some(reason) = refused {
        return Err(reason);
    }
    assert!(
        plan.operations
            .contains(&UpgradeOperation::KeepApp { target }),
        "{plan:?}"
    );
    let apply = || -> Result<(), String> {
        let mut backend = SystemUpgradeBackend::new(
            paths.ck_path(),
            None,
            targets.clone(),
            index.clone(),
            UpgradeOutput::Kept,
        )?;
        let report = execute_upgrade(&plan, &mut backend).map_err(|error| error.to_string())?;
        if let Some(failure) = report.app_failure() {
            return Err(failure.to_owned());
        }
        backend.finish_index_publication()
    };
    if backup {
        let plan = crate::setup::upgrade_backup::plan_backup(&plan, &targets, &index, None, false)?;
        let execution = plan.apply(None, true, apply)?;
        execution.result?;
        // None of the installed files changed, so there is nothing to put back.
        assert!(!execution.recorded);
        Ok(())
    } else {
        apply()
    }
}

#[test]
fn desktop_needs_an_explicit_request_or_a_first_install_on_every_system() {
    let app = Component::AlfonsoDesktop;
    let install = SetupOperation::InstallComponent { component: app };
    let mut observed = SetupObserved::unconfigured_current_host();
    // The credential vault (Claustrum) is required, and this fixture has no
    // release for it. Mark it as installed so that it doesn't stop the plan.
    observed.claustrum_binaries_owned = true;
    observed
        .components
        .insert(Component::Claustrum, ComponentState::Correct);
    let explicit = SetupRequest::install(vec![app]);
    let mut first = SetupRequest::install(vec![]);
    first.first_install = true;
    for platform in AlphaTarget::ALL {
        observed.platform = PlatformObservation::Supported(platform);
        observed.unowned_binaries.clear();
        observed
            .releases
            .insert(app, ReleaseAvailability::Available);
        observed.components.insert(app, ComponentState::Missing);
        assert_eq!(component_binaries_for_target(app, platform), [LINUX_APP_ID]);
        let bare = plan_setup(&observed, &SetupRequest::install(vec![]));
        assert!(bare.operations.iter().all(|op| op.component() != Some(app)));
        for request in [&explicit, &first] {
            assert!(plan_setup(&observed, request).operations.contains(&install));
        }
        observed.components.insert(app, ComponentState::Correct);
        assert!(plan_setup(&observed, &explicit)
            .operations
            .contains(&install));

        // Without a release for this computer a first install leaves the app
        // out, even where someone's own app is in the place it would use.
        observed.components.insert(app, ComponentState::Missing);
        observed.unowned_binaries.insert(
            app,
            vec![UnownedBinary {
                path: "/someone/else".into(),
                version: None,
                release_version: None,
            }],
        );
        let linux = matches!(platform, AlphaTarget::LinuxX64 | AlphaTarget::LinuxArm64);
        for (request, stops) in [(&first, true), (&explicit, !linux)] {
            let plan = plan_setup(&observed, request);
            assert_eq!(plan.is_authorized(), !stops, "{platform}: {plan:?}");
            if stops {
                assert_eq!(plan.mutation_count(), 0);
                assert!(plan.render().contains("Move it aside"));
            }
        }
        observed.releases.insert(
            app,
            ReleaseAvailability::NotYetPublished {
                release_tag: "no published release".into(),
                missing_asset: "alfonso-desktop.zip".into(),
            },
        );
        let plan = plan_setup(&observed, &first);
        // An Intel Mac waits until every part has a download, the app too.
        if platform == AlphaTarget::DarwinX64 {
            assert!(!plan.is_authorized(), "{plan:?}");
            assert_eq!(plan.mutation_count(), 0);
            assert!(plan
                .render()
                .contains("these parts don't have downloads yet: Alfonso"));
            continue;
        }
        assert!(plan.is_authorized(), "{platform}: {plan:?}");
        assert!(plan.operations.iter().all(|op| op.component() != Some(app)));
        assert!(plan.outcomes.iter().any(
            |outcome| matches!(outcome, PlanOutcome::LeftOut { component, .. } if *component == app)
        ));
    }
}

#[test]
fn desktop_requires_the_page_view_and_bus_helpers() {
    let staging = ScratchDir::new("desktop-required-helper");
    fs::write(staging.join(PDF_HELPER), b"PDF helper").unwrap();
    for helper in [PAGE_VIEW_HELPER, BUS_HELPER] {
        assert_eq!(
            validate_helpers(&staging.join(LINUX_APP_ID)).unwrap_err(),
            format!("the Alfonso Desktop archive has no {helper} at its root")
        );
        fs::write(staging.join(helper), b"helper").unwrap();
    }
    validate_helpers(&staging.join(LINUX_APP_ID)).unwrap();
}

fn menu_fixture(root: &Path) -> (Place, Inventory, PathBuf) {
    let place = Place {
        app: root.join("app/alfonso-desktop"),
        entry: root.join("applications/alfonso.desktop"),
        icon: root.join("Alfonso/app-icon.png"),
        ck: root.join("cortexkit/cmd/ck"),
    };
    fs::create_dir(place.entry.parent().unwrap()).unwrap();
    let candidate = root.join("alfonso-desktop");
    fs::write(candidate.with_file_name("alfonso.png"), b"default icon").unwrap();
    (
        place,
        Inventory::empty(root.join("inventory.json"), "test"),
        candidate,
    )
}

fn commit_menu(place: &Place, inventory: &mut Inventory, candidate: &Path) -> String {
    inventory.start_transaction().unwrap();
    place_menu(place, inventory, Some(candidate)).unwrap();
    inventory
        .commit_transaction(&mut super::super::install_journal::bootstrap::FileRecovery)
        .unwrap();
    fs::read_to_string(&place.entry).unwrap()
}

#[test]
fn catalog_link_desktop_entry_uses_only_the_installed_release_opener() {
    let root = ScratchDir::new("desktop-catalog-link");
    let (place, mut inventory, candidate) = menu_fixture(root.path());
    let scheme = "\nMimeType=x-scheme-handler/alfonso;\n";
    fs::create_dir(place.app.parent().unwrap()).unwrap();
    fs::write(&place.app, b"installed Alfonso").unwrap();
    let unowned = commit_menu(&place, &mut inventory, &candidate);
    assert!(!unowned.contains(scheme));
    inventory.record(
        "managed-binary",
        &place.app,
        Map::from_iter([
            (
                "sha256".into(),
                files::digest(&place.app).unwrap().unwrap().into(),
            ),
            ("archive_sha256".into(), "a".repeat(64).into()),
        ]),
    );
    let ck_entry = commit_menu(&place, &mut inventory, &candidate);
    assert!(ck_entry.contains(&format!(
        "\nExec=\"{}\" app open alfonso-desktop %u\n",
        place.ck.display()
    )));
    assert!(ck_entry.contains(scheme));

    let launcher = place.app.with_file_name(LINUX_LAUNCHER);
    fs::write(&launcher, b"release launcher").unwrap();
    inventory.record(
        "managed-binary",
        &launcher,
        Map::from_iter([
            (
                "sha256".into(),
                files::digest(&launcher).unwrap().unwrap().into(),
            ),
            ("component".into(), APP_ID.into()),
        ]),
    );
    let launcher_entry = commit_menu(&place, &mut inventory, &candidate);
    assert!(launcher_entry.contains(&format!("\nExec=\"{}\" %u\n", launcher.display())));
    assert!(launcher_entry.contains(scheme));
    assert!(place.recognizes_entry(launcher_entry.as_bytes()).unwrap());

    let foreign = launcher_entry.replace(&*launcher.to_string_lossy(), "/usr/bin/other-opener");
    fs::write(&place.entry, &foreign).unwrap();
    fs::remove_file(&place.icon).unwrap();
    assert_eq!(commit_menu(&place, &mut inventory, &candidate), foreign);
    assert!(place.icon.is_file());
}

#[test]
fn desktop_icon_updates_stock_but_preserves_a_theme_pick() {
    let root = ScratchDir::new("desktop-theme-icon");
    let (place, mut inventory, candidate) = menu_fixture(root.path());
    let theme = root.join("icons/hicolor/256x256/apps/io.cortexkit.alfonso-desktop.png");
    let named = "\nIcon=io.cortexkit.alfonso-desktop\n";
    assert!(commit_menu(&place, &mut inventory, &candidate).contains(named));
    assert_eq!(fs::read(&theme).unwrap(), b"default icon");
    assert_eq!(
        fs::metadata(&theme).unwrap().permissions().mode() & 0o777,
        0o644
    );
    for folder in theme.ancestors().skip(1).take(4) {
        assert_eq!(
            fs::metadata(folder).unwrap().permissions().mode() & 0o777,
            0o755
        );
    }

    let hicolor = theme.ancestors().nth(3).unwrap();
    fs::File::open(hicolor)
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH)
        .unwrap();
    fs::write(candidate.with_file_name("alfonso.png"), b"new stock icon").unwrap();
    // Reload the inventory from disk, as the next update would.
    let mut inventory = Inventory::load(inventory.manifest(), "test").unwrap();
    assert!(commit_menu(&place, &mut inventory, &candidate).contains(named));
    assert_eq!(fs::read(&theme).unwrap(), b"new stock icon");
    assert!(fs::metadata(hicolor).unwrap().modified().unwrap() > std::time::UNIX_EPOCH);
    assert_eq!(fs::read(&place.icon).unwrap(), b"default icon");

    fs::write(&theme, b"person's theme icon").unwrap();
    assert!(commit_menu(&place, &mut inventory, &candidate).contains(named));
    assert_eq!(fs::read(&theme).unwrap(), b"person's theme icon");
}

#[test]
fn desktop_icon_preserves_a_theme_pick_without_a_receipt() {
    let root = ScratchDir::new("desktop-unrecorded-theme-icon");
    let (place, mut inventory, candidate) = menu_fixture(root.path());
    let theme = place.theme_icon();
    fs::create_dir_all(theme.parent().unwrap()).unwrap();
    fs::write(&theme, b"person's unrecorded theme icon").unwrap();
    let entry = commit_menu(&place, &mut inventory, &candidate);
    assert!(entry.contains("\nIcon=io.cortexkit.alfonso-desktop\n"));
    assert_eq!(fs::read(&theme).unwrap(), b"person's unrecorded theme icon");
}

#[test]
fn desktop_icon_copies_the_legacy_pick_on_first_theme_write() {
    let root = ScratchDir::new("desktop-legacy-icon-pick");
    let (place, mut inventory, candidate) = menu_fixture(root.path());
    fs::create_dir(place.icon.parent().unwrap()).unwrap();
    fs::write(&place.icon, b"person's legacy pick").unwrap();
    let entry = commit_menu(&place, &mut inventory, &candidate);
    assert!(entry.contains("\nIcon=io.cortexkit.alfonso-desktop\n"));
    assert_eq!(
        fs::read(place.theme_icon()).unwrap(),
        b"person's legacy pick"
    );
    assert_eq!(fs::read(&place.icon).unwrap(), b"person's legacy pick");
}

#[test]
fn desktop_icon_falls_back_to_the_legacy_path_when_the_theme_is_blocked() {
    let root = ScratchDir::new("desktop-theme-blocked");
    let (place, mut inventory, candidate) = menu_fixture(root.path());
    fs::create_dir(root.join("icons")).unwrap();
    fs::write(root.join("icons/hicolor"), b"not a directory").unwrap();
    let entry = commit_menu(&place, &mut inventory, &candidate);
    assert!(entry.contains(&format!("\nIcon={}\n", place.icon.display())));
    assert_eq!(fs::read(&place.icon).unwrap(), b"default icon");
    assert_eq!(
        place
            .remove_menu_icon(&place.entry, &mut inventory)
            .unwrap()
            .as_slice(),
        std::slice::from_ref(&place.icon)
    );
    assert!(!place.icon.exists());
    assert_eq!(
        fs::read(root.join("icons/hicolor")).unwrap(),
        b"not a directory"
    );
}

#[test]
fn desktop_unowned_legacy_entry_is_recognized_but_edit_is_not() {
    let root = ScratchDir::new("desktop-legacy-entry");
    let (place, mut inventory, candidate) = menu_fixture(root.path());
    let legacy = format!("[Desktop Entry]\nType=Application\nName=Alfonso Desktop\nExec=\"{}\" app open alfonso-desktop\nTerminal=false\nIcon={}\n", place.ck.display(), place.icon.display());
    fs::write(&place.entry, &legacy).unwrap();
    assert_eq!(place.occupied(None).unwrap(), None);
    inventory.start_transaction().unwrap();
    place_menu(&place, &mut inventory, Some(&candidate)).unwrap();
    let named = fs::read_to_string(&place.entry).unwrap();
    assert!(named.contains("\nName=Alfonso\n"));
    assert!(named.contains("\nIcon=io.cortexkit.alfonso-desktop\n"));
    inventory
        .undo_transaction(&mut super::super::install_journal::bootstrap::FileRecovery)
        .unwrap();
    assert_eq!(fs::read_to_string(&place.entry).unwrap(), legacy);
    assert!(!place.icon.exists());

    for template in [legacy, named] {
        let edited = template.replace("Terminal=false", "Terminal=true");
        fs::write(&place.entry, &edited).unwrap();
        assert_eq!(place.occupied(None).unwrap(), Some(place.entry.clone()));
        assert!(place_menu(&place, &mut inventory, Some(&candidate))
            .unwrap_err()
            .contains("without inventory ownership"));
        assert_eq!(fs::read_to_string(&place.entry).unwrap(), edited);
        assert!(!place.icon.exists());
    }
}

#[test]
fn desktop_entry_runs_the_apps_launcher_once_there_is_one() {
    let root = ScratchDir::new("desktop-entry-launcher");
    let (place, mut inventory, candidate) = menu_fixture(root.path());
    let runs = |place: &Place| {
        let entry = fs::read_to_string(&place.entry).unwrap();
        let line = entry
            .lines()
            .find(|line| line.starts_with("Exec="))
            .unwrap();
        line["Exec=".len()..].to_owned()
    };
    let through_ck = format!("\"{}\" app open alfonso-desktop", place.ck.display());
    let launcher = place.app.with_file_name(LINUX_LAUNCHER);
    let write = |inventory: &mut Inventory| {
        inventory.start_transaction().unwrap();
        place_menu(&place, inventory, Some(&candidate)).unwrap();
        inventory
            .commit_transaction(&mut super::super::install_journal::bootstrap::FileRecovery)
            .unwrap();
        runs(&place)
    };
    assert_eq!(write(&mut inventory), through_ck);
    fs::create_dir_all(launcher.parent().unwrap()).unwrap();
    fs::write(&launcher, b"launcher").unwrap();
    // Setup replaces an edited entry when its inventory still owns the path.
    fs::write(&place.entry, b"edited owned entry").unwrap();
    assert_eq!(write(&mut inventory), format!("\"{}\"", launcher.display()));
    // Both forms are setup's own, whichever app is there and whoever records it.
    for present in [true, false] {
        if !present {
            fs::remove_file(&launcher).unwrap();
        }
        let entry = fs::read(&place.entry).unwrap();
        assert!(place.recognizes_entry(&entry).unwrap());
    }
    let mut unrecorded = Inventory::empty(root.path().join("other.json"), "test");
    assert_eq!(write(&mut unrecorded), through_ck);
}

#[test]
fn desktop_icon_failure_does_not_prevent_writing_the_entry() {
    let root = ScratchDir::new("desktop-icon-write-failure");
    let (place, mut inventory, candidate) = menu_fixture(root.path());
    fs::write(place.icon.parent().unwrap(), b"not a directory").unwrap();
    fs::write(root.join("icons"), b"not a directory").unwrap();
    inventory.start_transaction().unwrap();
    place_menu(&place, &mut inventory, Some(&candidate)).unwrap();
    assert!(!fs::read_to_string(&place.entry).unwrap().contains("Icon="));
    inventory
        .commit_transaction(&mut super::super::install_journal::bootstrap::FileRecovery)
        .unwrap();
    assert_eq!(
        fs::read(place.icon.parent().unwrap()).unwrap(),
        b"not a directory"
    );
}

#[test]
fn desktop_icon_undo_leaves_preexisting_and_replacement_files() {
    let root = ScratchDir::new("desktop-icon-undo");
    let (place, mut inventory, candidate) = menu_fixture(root.path());
    fs::create_dir(place.icon.parent().unwrap()).unwrap();
    for preexisting in [true, false] {
        if preexisting {
            fs::write(&place.icon, b"my icon").unwrap();
        }
        inventory.start_transaction().unwrap();
        place_menu(&place, &mut inventory, Some(&candidate)).unwrap();
        if preexisting {
            assert_eq!(fs::read(&place.icon).unwrap(), b"my icon");
        } else {
            assert_eq!(fs::read(&place.icon).unwrap(), b"default icon");
            // Even the same bytes from another inode aren't ours to undo.
            let replacement = place.icon.with_file_name("replacement.png");
            fs::write(&replacement, b"default icon").unwrap();
            fs::rename(replacement, &place.icon).unwrap();
        }
        inventory
            .undo_transaction(&mut super::super::install_journal::bootstrap::FileRecovery)
            .unwrap();
        assert!(!place.entry.exists());
        assert!(!place.theme_icon().exists());
        assert_eq!(
            fs::read(&place.icon).unwrap(),
            if preexisting {
                b"my icon".as_slice()
            } else {
                b"default icon"
            }
        );
        fs::remove_file(&place.icon).unwrap();
    }
}

#[test]
fn desktop_icon_placement_undo_restores_the_entry_and_both_icon_paths() {
    let root = ScratchDir::new("desktop-theme-placement-undo");
    let (place, mut inventory, candidate) = menu_fixture(root.path());
    let theme = place.theme_icon();
    commit_menu(&place, &mut inventory, &candidate);
    let old_entry = place
        .entry_contents(EntryForm::ThroughCk, icon::EntryIcon::Legacy)
        .unwrap();
    fs::write(&place.entry, &old_entry).unwrap();
    fs::remove_file(&place.icon).unwrap();
    fs::write(candidate.with_file_name("alfonso.png"), b"new stock icon").unwrap();

    inventory.start_transaction().unwrap();
    place_menu(&place, &mut inventory, Some(&candidate)).unwrap();
    assert!(fs::read_to_string(&place.entry)
        .unwrap()
        .contains("\nIcon=io.cortexkit.alfonso-desktop\n"));
    assert_eq!(fs::read(&theme).unwrap(), b"new stock icon");
    assert_eq!(fs::read(&place.icon).unwrap(), b"new stock icon");
    inventory
        .undo_transaction(&mut super::super::install_journal::bootstrap::FileRecovery)
        .unwrap();
    assert_eq!(fs::read(&place.entry).unwrap(), old_entry);
    assert_eq!(fs::read(&theme).unwrap(), b"default icon");
    assert!(!place.icon.exists());
}

#[test]
fn desktop_icon_is_a_string_not_an_exec_argument() {
    let root = ScratchDir::new("desktop-icon-escape");
    let (mut place, _, _) = menu_fixture(root.path());
    place.icon = PathBuf::from("/a b\\c\t\r\n$%\"/icon.png");
    let text = String::from_utf8(
        place
            .entry_contents(EntryForm::ThroughCk, icon::EntryIcon::Legacy)
            .unwrap(),
    )
    .unwrap();
    assert!(text
        .lines()
        .any(|line| line == r#"Icon=/a\sb\\c\t\r\n$%"/icon.png"#));
}

#[test]
fn desktop_transactions_keep_signed_bytes_and_never_probe_the_app() {
    const CHILD: &str = "CK_DESKTOP_TRANSACTION_TEST_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let scratch = ScratchDir::new("desktop-transactions");
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "setup::desktop::tests::desktop_transactions_keep_signed_bytes_and_never_probe_the_app", "--nocapture"])
            .env(CHILD, "1")
            .env("HOME", scratch.path())
            .env("XDG_DATA_HOME", scratch.join("data with space"))
            .env("XDG_RUNTIME_DIR", scratch.join("runtime"))
            .env("XDG_CONFIG_HOME", scratch.join("config"))
            .env("CK_TEST_UPGRADE_UNDO_PRESENCE", "1")
            .env("CK_TEST_UPGRADE_UNDO_STACK_OK", "1")
            .env("CK_TEST_UPGRADE_PROTECTION", "unstamped")
            .env("CK_TEST_RELEASE_INDEX_PUBKEY", base64::engine::general_purpose::STANDARD.encode(key().verifying_key().to_bytes()))
            .output().unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(stdout.contains("1 passed"));
        print!("{stdout}");
        return;
    }
    let paths = LinuxPaths::from_env().unwrap();
    let app = paths.app_install_path();
    let page_view = app.with_file_name(PAGE_VIEW_HELPER);
    let pdf = app.with_file_name(PDF_HELPER);
    let data = paths.data_directory();
    let icon_dir = data.with_file_name("Alfonso");
    let icon = icon_dir.join("app-icon.png");
    let theme = data.with_file_name("icons/hicolor/256x256/apps/io.cortexkit.alfonso-desktop.png");
    fs::create_dir_all(paths.ck_path().parent().unwrap()).unwrap();
    fs::write(paths.ck_path(), b"bootstrapped ck fixture").unwrap();
    let guard = ScratchDir::new("desktop-releases");
    let marker = guard.join("app-was-run");
    let v1 = signed_release(guard.path(), &marker, "1.0.0", true);
    let v2 = signed_release(guard.path(), &marker, "2.0.0", true);
    let manifest = data.join("installer-manifest.json");
    let hold = InstallHold::take(&manifest, "desktop test", WAIT).unwrap();
    let root = paths.release_index_dir();

    for digest in [None, Some("11")] {
        let invalid = release(guard.path(), &marker, "0.1.0", digest, true);
        assert!(setup_app_failure(&paths, invalid.clone()).contains("executable_sha256"));
        assert!(!app.exists() && !page_view.exists() && !pdf.exists());
        assert!(!paths.launcher_path().exists());
        assert!(!icon.exists());
        assert!(!current_path(&root).exists() && !manifest.exists());
        fs::create_dir_all(app.parent().unwrap()).unwrap();
        fs::write(&app, test_app(&marker, "0.1.0")).unwrap();
        fs::set_permissions(&app, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(setup_app_failure(&paths, invalid).contains("executable_sha256"));
        assert_eq!(fs::read(&app).unwrap(), test_app(&marker, "0.1.0"));
        assert!(!page_view.exists() && !pdf.exists() && !manifest.exists());
        fs::remove_file(&app).unwrap();
    }

    for stage in ["placement", "swap", "commit"] {
        FAULT.set(Some(stage));
        let error = setup_app_failure(&paths, v1.clone());
        FAULT.set(None);
        assert!(
            error.contains(&format!("injected desktop failure at {stage}")),
            "{error}"
        );
        assert!(!app.exists() && !page_view.exists() && !pdf.exists());
        assert!(!paths.launcher_path().exists());
        assert!(!icon.exists(), "{stage} left the new icon behind");
        assert!(!theme.exists(), "{stage} left the new theme icon behind");
        assert!(!current_path(&root).exists() && !manifest.exists());
    }
    setup(&paths, v1.clone()).unwrap();
    assert_pair(&paths, &v1);
    assert_helper(&manifest, &page_view, b"helper for 1.0.0");
    assert_helper(&manifest, &pdf, b"PDF helper for 1.0.0");
    let launcher = fs::read_to_string(paths.launcher_path()).unwrap();
    assert_eq!(fs::read(&icon).unwrap(), b"icon for 1.0.0");
    assert_eq!(fs::read(&theme).unwrap(), b"icon for 1.0.0");
    assert_eq!(
        fs::metadata(&icon).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        fs::metadata(&icon_dir).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert!(launcher.lines().any(|line| line == "Name=Alfonso"));
    assert!(launcher
        .lines()
        .any(|line| line == "Icon=io.cortexkit.alfonso-desktop"));
    println!("{launcher}");
    assert_eq!(
        launcher.lines().find(|line| line.starts_with("Exec=")),
        Some(
            format!(
                "Exec=\"{}\" app open alfonso-desktop %u",
                paths.ck_path().display()
            )
            .as_str()
        )
    );
    let generation = fs::read_link(current_path(&root)).unwrap();
    #[cfg(feature = "test-support")]
    {
        let unchanged_inventory = fs::read(&manifest).unwrap();
        let count = fs::read_dir(&root).unwrap().count();
        setup(&paths, v1.clone()).unwrap();
        assert_eq!(fs::read_link(current_path(&root)).unwrap(), generation);
        assert_eq!(fs::read_dir(&root).unwrap().count(), count);
        assert_eq!(fs::read(&manifest).unwrap(), unchanged_inventory);
    }
    setup(&paths, v2.clone()).unwrap();
    assert_ne!(fs::read_link(current_path(&root)).unwrap(), generation);
    assert_eq!(read_kept_pair(&root).unwrap().bytes, v2.bytes);
    assert_eq!(fs::read(&app).unwrap(), test_app(&marker, "1.0.0"));

    fs::remove_file(current_path(&root)).unwrap();
    fs::remove_file(paths.launcher_path()).unwrap();
    setup(&paths, v1.clone()).unwrap();
    assert_pair(&paths, &v1);
    assert_eq!(fs::read_to_string(paths.launcher_path()).unwrap(), launcher);

    let config = data.join("subc.jsonc");
    fs::write(&config, b"{}\n").unwrap();
    let mut inventory = Inventory::load(&manifest, PLATFORM.label()).unwrap();
    inventory.record("configuration", &config, Map::new());
    inventory.save().unwrap();

    let old_row = inventory
        .entry_for_path("managed-binary", &app)
        .unwrap()
        .clone();
    let old_launcher = b"old launcher bytes";
    fs::write(paths.launcher_path(), old_launcher).unwrap();
    fs::remove_file(&icon).unwrap();
    let assert_restored = |legacy: Option<&[u8]>| {
        assert_eq!(fs::read(&app).unwrap(), test_app(&marker, "1.0.0"));
        assert_helper(&manifest, &page_view, b"helper for 1.0.0");
        assert_helper(&manifest, &pdf, b"PDF helper for 1.0.0");
        assert_eq!(fs::read(paths.launcher_path()).unwrap(), old_launcher);
        assert_eq!(fs::read(&icon).ok().as_deref(), legacy);
        assert_eq!(fs::read(&theme).unwrap(), b"icon for 1.0.0");
        let inventory = Inventory::load(&manifest, PLATFORM.label()).unwrap();
        assert_eq!(
            inventory.entry_for_path("managed-binary", &app).unwrap(),
            &old_row
        );
    };
    for digest in [None, Some("23")] {
        let invalid = release(guard.path(), &marker, "1.5.0", digest, true);
        let error = update_app(&paths, invalid).unwrap_err();
        assert!(error.contains("executable_sha256"), "{error}");
        assert_restored(None);
        crate::setup::waiting_app::discard(&data);
    }
    for stage in ["placement", "swap", "commit"] {
        // The old list is the current one again, so that this step publishes too.
        setup(&paths, v1.clone()).unwrap();
        fs::write(paths.launcher_path(), old_launcher).unwrap();
        FAULT.set(Some(stage));
        let error = update_app(&paths, v2.clone()).unwrap_err();
        FAULT.set(None);
        crate::setup::waiting_app::discard(&data);
        assert!(
            error.contains(&format!("injected desktop failure at {stage}")),
            "{error}"
        );
        assert_restored(None);
    }

    // The upgrade itself changes nothing about the app, and undoing it deletes
    // the version that waits.
    setup(&paths, v1.clone()).unwrap();
    fs::write(paths.launcher_path(), old_launcher).unwrap();
    let legacy_pick = b"person's legacy pick";
    fs::write(&icon, legacy_pick).unwrap();
    staged_upgrade(&paths, v2.clone(), true).unwrap();
    assert_restored(Some(legacy_pick));
    let waiting = data.join("setup/app-next");
    assert_eq!(fs::read_dir(&waiting).unwrap().count(), 1);
    assert_eq!(read_kept_pair(&root).unwrap().bytes, v2.bytes);
    let undo = crate::window::UndoReport::undo_here(None);
    assert_eq!(undo.exit(), 0, "{}", undo.human());
    assert_eq!(
        undo.human(),
        "Alfonso 2.0.0 won't be installed. Nothing else changed. The next update offers it again."
    );
    assert_restored(Some(legacy_pick));
    fs::remove_file(&icon).unwrap();
    assert!(!waiting.exists());
    // An entry that somebody changed would stay as it is.
    fs::remove_file(paths.launcher_path()).unwrap();
    update_app(&paths, v2.clone()).unwrap();
    assert_pair(&paths, &v2);
    assert_helper(&manifest, &page_view, b"helper for 2.0.0");
    assert_helper(&manifest, &pdf, b"PDF helper for 2.0.0");
    assert_eq!(fs::read(&icon).unwrap(), b"icon for 2.0.0");
    assert_eq!(fs::read(&theme).unwrap(), b"icon for 2.0.0");
    assert_eq!(fs::read_to_string(paths.launcher_path()).unwrap(), launcher);
    assert!(!waiting.exists());

    let mut inventory = Inventory::load(&manifest, PLATFORM.label()).unwrap();
    assert_eq!(
        inventory.entry_for_path("managed-binary", &app).unwrap()["version"],
        "2.0.0"
    );
    let system = runtime::runtime_paths(RuntimePlatform::Linux, &data.join("bin"), &data);
    let executable = paths.ck_path();
    let mut runner = SystemCommandRunner;
    let mut recovery = SystemRecovery {
        executable: &executable,
        lifecycle: Default::default(),
        connection: None,
        platform: RuntimePlatform::Linux,
        paths: &system,
        runner: &mut runner,
        module_control: None,
    };
    let current = current_generation(&root).unwrap();
    fs::write(&theme, b"person's theme pick").unwrap();
    let hicolor = theme.ancestors().nth(3).unwrap();
    fs::File::open(hicolor)
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH)
        .unwrap();
    inventory.start_transaction().unwrap();
    super::super::uninstall::remove_desktop(
        &mut inventory,
        &mut SystemCommandRunner,
        &mut Default::default(),
    )
    .unwrap();
    inventory.commit_transaction(&mut recovery).unwrap();
    assert!(!app.exists() && !page_view.exists() && !pdf.exists());
    assert!(!paths.launcher_path().exists());
    assert!(!icon_dir.exists());
    assert!(!theme.ancestors().nth(2).unwrap().exists());
    assert!(fs::metadata(hicolor).unwrap().modified().unwrap() > std::time::UNIX_EPOCH);
    assert_eq!(
        current_generation(&root).unwrap(),
        current,
        "desktop-only removal leaves the shared index in place"
    );
    assert_eq!(read_kept_pair(&root).unwrap().bytes, v2.bytes);
    setup(&paths, v2.clone()).unwrap();
    let log = icon_dir.join("app.log");
    fs::write(&log, b"log to retain").unwrap();
    let foreign = theme.with_file_name("foreign.png");
    fs::write(&foreign, b"another app's icon").unwrap();
    let mut inventory = Inventory::load(&manifest, PLATFORM.label()).unwrap();
    inventory.start_transaction().unwrap();
    super::super::uninstall::uninstall(
        RuntimePlatform::Linux,
        &system,
        None,
        &mut SystemCommandRunner,
        &mut inventory,
        &data.join("subc.jsonc"),
        &[],
    )
    .unwrap();
    super::super::index_publication::unpublish(&mut inventory).unwrap();
    inventory.commit_transaction(&mut recovery).unwrap();
    assert!(!app.exists() && !page_view.exists() && !pdf.exists());
    assert!(!paths.launcher_path().exists());
    assert!(!icon.exists());
    assert!(!theme.exists());
    assert_eq!(fs::read(&foreign).unwrap(), b"another app's icon");
    assert_eq!(fs::read(&log).unwrap(), b"log to retain");
    super::super::index_publication::remove_after_uninstall(&manifest).unwrap();
    assert!(!root.exists());

    let legacy = signed_release(guard.path(), &marker, "0.9.0", false);
    fs::write(&app, test_app(&marker, "0.9.0")).unwrap();
    fs::set_permissions(&app, fs::Permissions::from_mode(0o755)).unwrap();
    let unowned = observe_unowned_binaries(
        Component::AlfonsoDesktop,
        &data.join("bin"),
        &inventory,
        &legacy,
        PLATFORM,
    );
    assert_eq!(unowned.len(), 1);
    assert_eq!(unowned[0].path, app);
    assert_eq!(unowned[0].version, None);
    setup(&paths, legacy.clone()).unwrap();
    assert!(!icon.exists());
    assert!(!fs::read_to_string(paths.launcher_path())
        .unwrap()
        .contains("Icon="));
    assert_pair(&paths, &legacy);
    assert_helper(&manifest, &page_view, b"helper for 0.9.0");
    let inventory = Inventory::load(&manifest, PLATFORM.label()).unwrap();
    assert!(!pdf.exists());
    assert!(!inventory.owns_path("managed-binary", &pdf));

    fs::write(&pdf, b"unowned PDF helper").unwrap();
    let refusal = super::super::text::unowned_binary_refusal(&pdf);
    let error = update_app(&paths, v2.clone()).unwrap_err();
    assert!(error.contains(&refusal), "{error}");
    assert_eq!(fs::read(&app).unwrap(), test_app(&marker, "0.9.0"));
    assert_helper(&manifest, &page_view, b"helper for 0.9.0");
    assert_eq!(fs::read(&pdf).unwrap(), b"unowned PDF helper");
    crate::setup::waiting_app::discard(&data);
    let mut inventory = Inventory::load(&manifest, PLATFORM.label()).unwrap();

    inventory.start_transaction().unwrap();
    super::super::uninstall::remove_desktop(
        &mut inventory,
        &mut SystemCommandRunner,
        &mut Default::default(),
    )
    .unwrap();
    inventory.commit_transaction(&mut recovery).unwrap();
    assert!(!app.exists() && !page_view.exists());
    assert_eq!(fs::read(&pdf).unwrap(), b"unowned PDF helper");
    assert!(setup_app_failure(&paths, v2).contains(&refusal));
    assert!(!app.exists() && !page_view.exists());
    assert_eq!(fs::read(&pdf).unwrap(), b"unowned PDF helper");
    assert!(!marker.exists(), "setup or upgrade ran the app");
    drop(hold);
}
