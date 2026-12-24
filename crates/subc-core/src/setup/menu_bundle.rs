use std::path::Path;

use super::{app_bundle::RELEASE_TEAM, runtime::CommandRunner};

// Match the bundle and its main executable. The leading '=' tells codesign to
// read the requirement inline instead of from a file.
const REQUIREMENT: &str = concat!(
    "=identifier \"io.cortexkit.menu\"",
    " and info[CFBundleIdentifier] = \"io.cortexkit.menu\"",
    " and info[CFBundleExecutable] = \"ck-menu\"",
);

pub(super) fn verify_bundle<R: CommandRunner + ?Sized>(
    bundle: &Path,
    runner: &mut R,
) -> Result<(), String> {
    let result = runner.run(
        "/usr/bin/codesign",
        &[
            "--verify".into(),
            "--strict".into(),
            "-R".into(),
            format!("{REQUIREMENT} and {RELEASE_TEAM}"),
            bundle.to_string_lossy().into_owned(),
        ],
    )?;
    if !result.success {
        return Err(format!(
            "refusal: menu bundle signature verification failed: {}",
            result.explanation()
        ));
    }
    Ok(())
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;
    use crate::setup::runtime::SystemCommandRunner;
    use std::fs;

    #[test]
    fn macos_menu_verifier_rejects_an_ad_hoc_signature_with_the_correct_id() {
        let scratch = cortexkit_test_support::ScratchDir::new("menu-adhoc-signature");
        let bundle = scratch.path().join("CortexKit.app");
        let macos = bundle.join("Contents/MacOS");
        fs::create_dir_all(&macos).unwrap();
        fs::copy("/usr/bin/true", macos.join("ck-menu")).unwrap();
        fs::write(
            bundle.join("Contents/Info.plist"),
            r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
<key>CFBundleIdentifier</key><string>io.cortexkit.menu</string>
<key>CFBundleExecutable</key><string>ck-menu</string>
<key>CFBundlePackageType</key><string>APPL</string>
</dict></plist>"#,
        )
        .unwrap();
        let mut runner = SystemCommandRunner;
        let bundle_arg = bundle.to_string_lossy().into_owned();
        for args in [
            vec![
                "--force".into(),
                "--sign".into(),
                "-".into(),
                bundle_arg.clone(),
            ],
            vec!["--verify".into(), "--strict".into(), bundle_arg],
        ] {
            let result = runner.run("/usr/bin/codesign", &args).unwrap();
            assert!(result.success, "{}", result.explanation());
        }
        let error = verify_bundle(&bundle, &mut runner).unwrap_err();
        assert!(
            error.contains("failed to satisfy specified code requirement"),
            "{error}"
        );
    }
}
