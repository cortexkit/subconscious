use super::*;

use crate::program_origin::unstamped::tests::{component, release_test_sandbox, write_generation};
use cortexkit_release_index::kept;
use serde_json::json;

struct Fixture {
    root: PathBuf,
    policy: OperatorAppPolicy,
}

impl Fixture {
    fn new(test: &str) -> Option<Self> {
        let sandbox = release_test_sandbox(test)?;
        let mut policy: OperatorAppPolicy = super::super::tests::test_policy().into();
        let root = sandbox.join("release-index");
        #[cfg(target_os = "linux")]
        {
            policy.linux_release_index_dir = Some(root.clone());
        }
        #[cfg(windows)]
        {
            let install_index = sandbox.join("windows-data/cortexkit/release-index");
            assert_eq!(
                OperatorAppPolicy::default().windows_release_index_dir,
                Some(install_index)
            );
            policy.windows_release_index_dir = Some(root.clone());
        }
        Some(Self { root, policy })
    }

    fn generation(
        &self,
        version: &str,
        digest: &str,
        floor: Option<&str>,
        signed: bool,
    ) -> PathBuf {
        let id = self.policy.release_index_identity().unwrap();
        let mut desktop = component(json!(version), id, digest);
        if let Some(floor) = floor {
            desktop["min_version"] = json!(floor);
        }
        write_generation(&self.root, &json!({(id): desktop}), signed).0
    }

    fn set_current(&self, generation: &Path) {
        kept::swap_current(&self.root, generation).unwrap();
    }

    fn verify(&self, digest: &str) -> Result<(), ImageRefusal> {
        let current = CurrentRelease::read(&self.policy)?;
        expected_digest(&self.policy, &current, digest)
    }
}

#[test]
fn setup_image_check_accepts_signed_history_and_a_trusted_build_at_that_path() {
    use crate::operator_apps::checksum_builds::ChecksumBuilds;
    use subc_control::ChecksumAppBuild;

    let Some(mut fixture) = Fixture::new(concat!(
        module_path!(),
        "::setup_image_check_accepts_signed_history_and_a_trusted_build_at_that_path"
    )) else {
        return;
    };
    let installed = fixture.root.join("installed.exe");
    let signed = b"older signed Alfonso";
    let signed_digest = super::super::image_digest(signed.as_slice()).unwrap();
    fixture.generation("1.2.10", &signed_digest, None, true);
    fixture.set_current(&fixture.generation("1.2.11", &"0".repeat(64), None, true));
    std::fs::write(&installed, signed).unwrap();

    let check = |fixture: &Fixture| super::super::check_setup_image(&fixture.policy, &installed);
    let verified = check(&fixture).unwrap();
    assert!(!verified.trusted_build);
    assert_eq!(verified.digest, signed_digest);

    let local = b"local Alfonso";
    let local_digest = super::super::image_digest(local.as_slice()).unwrap();
    std::fs::write(&installed, local).unwrap();
    let other = fixture.root.join("other.exe");
    std::fs::write(&other, local).unwrap();
    let grant = |path: &Path| {
        ChecksumBuilds::memory(vec![ChecksumAppBuild::new(
            local_digest.clone(),
            path.to_str().unwrap().into(),
            None,
            0,
        )])
    };
    fixture.policy.checksum_builds = grant(&other).into();
    assert!(check(&fixture).is_err());
    fixture.policy.checksum_builds = grant(&installed).into();
    let verified = check(&fixture).unwrap();
    assert!(verified.trusted_build);
    assert_eq!(verified.digest, local_digest);
}

#[test]
fn kept_app_release_current_wins_but_a_bad_current_never_falls_back() {
    let Some(fixture) = Fixture::new(concat!(
        module_path!(),
        "::kept_app_release_current_wins_but_a_bad_current_never_falls_back"
    )) else {
        return;
    };
    let digest = super::super::image_digest(b"installed desktop".as_slice()).unwrap();
    fixture.set_current(&fixture.generation("1.2.9", &digest, None, true));
    assert!(matches!(fixture.verify(&digest), Err(BelowFloor)));

    let current = fixture.generation("1.2.10", &digest, None, true);
    fixture.generation("1.2.11", &digest, None, true);
    fixture.set_current(&current);
    assert!(fixture.verify(&digest).is_ok());
    assert!(matches!(
        fixture.verify(&"0".repeat(64)),
        Err(DigestMismatch)
    ));

    let bad = fixture.generation("1.2.12", &"0".repeat(64), None, false);
    fixture.set_current(&bad);
    assert!(matches!(
        fixture.verify(&digest),
        Err(IndexSignatureInvalid)
    ));
}

#[cfg(not(feature = "dev-desktop-approval"))]
#[test]
fn kept_app_release_shipped_floor_starts_at_the_first_public_version() {
    let Some(mut fixture) = Fixture::new(concat!(
        module_path!(),
        "::kept_app_release_shipped_floor_starts_at_the_first_public_version"
    )) else {
        return;
    };
    fixture.policy = OperatorAppPolicy::default();
    #[cfg(target_os = "linux")]
    {
        fixture.policy.linux_release_index_dir = Some(fixture.root.clone());
    }
    #[cfg(windows)]
    {
        fixture.policy.windows_release_index_dir = Some(fixture.root.clone());
    }
    let digest = "a".repeat(64);
    for (version, accepted) in [
        ("0.2.0", false),
        ("0.2.1-rc.1", false),
        ("0.2.1", true),
        ("0.2.2", true),
        ("1.0.0", true),
    ] {
        fixture.set_current(&fixture.generation(version, &digest, None, true));
        match fixture.verify(&digest) {
            Ok(()) => assert!(accepted, "{version}"),
            Err(BelowFloor) => assert!(!accepted, "{version}"),
            Err(other) => panic!("{version}: {other:?}"),
        }
        assert!(
            matches!(fixture.verify(&"0".repeat(64)), Err(DigestMismatch)),
            "{version}: a changed file"
        );
    }
    let id = fixture.policy.release_index_identity().unwrap();
    for version in [json!(null), json!("0.2"), json!("newest")] {
        let list = json!({(id): component(version.clone(), id, &digest)});
        fixture.set_current(&write_generation(&fixture.root, &list, true).0);
        assert!(fixture.verify(&digest).is_err(), "{version}");
    }
}

#[test]
fn kept_app_release_history_requires_agreement_and_current_admission() {
    let Some(fixture) = Fixture::new(concat!(
        module_path!(),
        "::kept_app_release_history_requires_agreement_and_current_admission"
    )) else {
        return;
    };
    let installed = "a".repeat(64);
    let new = "b".repeat(64);
    fixture.generation("1.2.10", &installed, None, true);
    fixture.generation("1.2.10", &installed, None, true);
    fixture.generation("1.2.11", &installed, None, false);
    fixture.set_current(&fixture.generation("1.2.12", &new, Some("1.2.11"), true));
    assert!(matches!(fixture.verify(&installed), Err(BelowFloor)));
    fixture.set_current(&fixture.generation("1.2.9", &new, None, true));
    assert!(matches!(fixture.verify(&installed), Err(BelowFloor)));
    fixture.set_current(&fixture.generation("1.2.12", &new, None, true));
    assert!(fixture.verify(&installed).is_ok());
    fixture.generation("1.2.11", &installed, None, true);
    assert!(matches!(fixture.verify(&installed), Err(DigestMismatch)));
}

#[cfg(windows)]
#[test]
fn kept_app_release_windows_also_reads_legacy_symlink() {
    let Some(fixture) = Fixture::new(concat!(
        module_path!(),
        "::kept_app_release_windows_also_reads_legacy_symlink"
    )) else {
        return;
    };
    let digest = "a".repeat(64);
    let generation = fixture.generation("1.2.10", &digest, None, true);
    match std::os::windows::fs::symlink_dir(&generation, kept::current_path(&fixture.root)) {
        Ok(()) => assert!(fixture.verify(&digest).is_ok()),
        Err(error) if error.raw_os_error() == Some(1314) => {
            eprintln!("legacy symlink fixture requires Windows symlink creation privilege");
        }
        Err(error) => panic!("could not create legacy symlink fixture: {error}"),
    }
}
