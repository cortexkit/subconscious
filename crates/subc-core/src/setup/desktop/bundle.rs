//! The macOS app bundle: its signature, its fixed programs and its removal.

use std::path::Path;

use super::super::{
    app_bundle::AppBundle, install_journal::bundle, inventory::Inventory, runtime::CommandRunner,
    uninstall::UninstallReport,
};

/// The install manifest field that holds the digest of the whole bundle. The
/// row's `sha256` covers only the main program.
pub(super) const TREE_DIGEST: &str = "bundle_sha256";

/// Checks that the bundle is signed as Alfonso by the CortexKit team. The
/// service trusts Alfonso to send a person's approvals only from a certain
/// version on. That isn't checked here, but before setup opens the app.
pub(in crate::setup) fn verify_bundle<R: CommandRunner + ?Sized>(
    bundle: &Path,
    runner: &mut R,
) -> Result<(), String> {
    let result = runner.run(
        "/usr/bin/codesign",
        &[
            "--verify".into(),
            "--deep".into(),
            "--strict".into(),
            "-R".into(),
            // The leading '=' reads the requirement inline, not from a file.
            format!("={}", requirement()),
            bundle.to_string_lossy().into_owned(),
        ],
    )?;
    if !result.success {
        return Err(format!(
            "refusal: Alfonso app signature verification failed: {}",
            result.explanation()
        ));
    }
    Ok(())
}

/// The signature rule the service applies to a running Alfonso. Test builds
/// can name another rule, because tests have no release certificate.
fn requirement() -> String {
    #[cfg(feature = "test-support")]
    if let Ok(requirement) = std::env::var("CK_TEST_MACOS_APP_REQUIREMENT") {
        return requirement;
    }
    subc_daemon::operator_apps::MACOS_REQUIREMENT.into()
}

#[cfg(target_os = "macos")]
pub(super) fn check_layout(bundle: &Path) -> Result<(), String> {
    for program in [
        "Contents/MacOS/alfonso-desktop",
        "Contents/Helpers/alfonso-desktop-pdf",
    ] {
        if !bundle.join(program).is_file() {
            return Err(format!("the Alfonso Desktop archive has no {program}"));
        }
    }
    Ok(())
}

/// Removes the bundle that contains `app`. A bundle whose files changed after
/// setup placed it stays, like any other changed program.
pub(in crate::setup) fn remove_bundle(
    kind: &str,
    app: &Path,
    inventory: &mut Inventory,
    runner: &mut impl CommandRunner,
    report: &mut UninstallReport,
) -> Result<(), String> {
    let bundle = AppBundle::Desktop
        .containing_bundle(app)
        .ok_or("the Alfonso app path is not inside its bundle")?;
    let recorded = inventory
        .entry_for_path(kind, app)
        .and_then(|row| row.get(TREE_DIGEST)?.as_str().map(str::to_owned));
    if let Some(actual) = bundle::tree_digest(bundle)? {
        if recorded != Some(actual) {
            report.keep_changed_app(bundle, Some("Alfonso"));
            return Ok(());
        }
        let transaction = inventory
            .transaction()
            .ok_or("removing the Alfonso app requires an install transaction")?;
        #[cfg(target_os = "macos")]
        crate::setup::install_journal::desktop_bundle::remove(
            transaction.journal(),
            bundle,
            runner,
        )?;
        #[cfg(not(target_os = "macos"))]
        bundle::remove(transaction.journal(), bundle, runner)?;
        report.removed.push(bundle.to_owned());
    }
    inventory.remove_owned_path(kind, app);
    Ok(())
}
