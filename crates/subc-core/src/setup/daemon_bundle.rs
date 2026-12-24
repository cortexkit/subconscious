//! The candidate daemon bundle is staged and verified before the installed bundle moves.

#[cfg(unix)]
use std::fs;
use std::path::{Path, PathBuf};

#[cfg(unix)]
use super::runtime::CommandRunner;

pub(super) const NAME: &str = "Subconscious.app";
#[cfg(unix)]
const APP_ID: &str = "5R5846NBPW.io.cortexkit.daemon";
pub(super) const EXECUTABLE: &str = "Contents/MacOS/ck-subc";

pub(super) fn bundle_path(binary_home: &Path) -> PathBuf {
    binary_home
        .parent()
        .unwrap_or(binary_home)
        .join("apps")
        .join(NAME)
}

pub(super) fn executable(binary_home: &Path) -> PathBuf {
    bundle_path(binary_home).join(EXECUTABLE)
}

pub(super) fn containing_bundle(executable: &Path) -> Option<&Path> {
    super::app_bundle::AppBundle::Daemon.containing_bundle(executable)
}

pub(super) fn binary_home(daemon: &Path) -> Result<PathBuf, String> {
    if let Some(bundle) = containing_bundle(daemon) {
        return bundle
            .parent()
            .and_then(Path::parent)
            .map(|root| root.join("bin"))
            .ok_or_else(|| "daemon bundle has no data directory".into());
    }
    daemon
        .parent()
        .map(Path::to_path_buf)
        .ok_or_else(|| "daemon has no binary directory".into())
}

#[cfg(unix)]
fn run<R: CommandRunner + ?Sized>(
    runner: &mut R,
    program: &str,
    args: &[String],
) -> Result<String, String> {
    let result = runner.run(program, args)?;
    if !result.success {
        return Err(format!("{program}: {}", result.explanation()));
    }
    Ok(result.stdout)
}

/// Reads the property list inside a provisioning profile, which Apple ships
/// as signed CMS data.
///
/// `security cms -D` would also store the profile's certificates in the login
/// keychain. That fails over SSH, where the login keychain is locked, and
/// leaves certificates behind elsewhere. `openssl` only reads the file. It
/// checks the signature but not who signed it: `codesign` has already verified
/// the bundle that seals this file.
#[cfg(unix)]
fn decode_profile<R: CommandRunner + ?Sized>(
    profile: &Path,
    runner: &mut R,
) -> Result<String, String> {
    run(
        runner,
        "openssl",
        &[
            "smime".into(),
            "-verify".into(),
            "-noverify".into(),
            "-inform".into(),
            "DER".into(),
            "-in".into(),
            profile.to_string_lossy().into_owned(),
        ],
    )
}

/// Checks a daemon bundle's code signature and that its embedded profile
/// names the daemon's application identifier. The profile is decoded to a
/// scratch file beside the bundle, with a name no one can have prepared,
/// created exclusively and removed afterwards.
#[cfg(unix)]
pub(super) fn verify_bundle<R: CommandRunner + ?Sized>(
    bundle: &Path,
    runner: &mut R,
) -> Result<(), String> {
    run(
        runner,
        "codesign",
        &[
            "--verify".into(),
            "--strict".into(),
            bundle.to_string_lossy().into_owned(),
        ],
    )
    .map_err(|error| format!("refusal: daemon bundle signature verification failed: {error}"))?;
    let profile = bundle.join("Contents/embedded.provisionprofile");
    let decoded = decode_profile(&profile, runner)?;
    // Decode outside the signed bundle: an extra file inside it would
    // invalidate the resource seal we just checked.
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or_default();
    let plist = bundle.with_file_name(format!(
        ".{NAME}.profile.{}.{nonce}.plist",
        std::process::id()
    ));
    {
        use std::io::Write as _;
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
            options.custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32);
        }
        options
            .open(&plist)
            .and_then(|mut file| file.write_all(decoded.as_bytes()))
            .map_err(|error| format!("could not write {}: {error}", plist.display()))?;
    }
    let identifier = run(
        runner,
        "/usr/libexec/PlistBuddy",
        &[
            "-c".into(),
            "Print :Entitlements:com.apple.application-identifier".into(),
            plist.to_string_lossy().into_owned(),
        ],
    );
    let _ = fs::remove_file(&plist);
    if identifier?.trim() != APP_ID {
        return Err("refusal: embedded profile application-identifier does not match 5R5846NBPW.io.cortexkit.daemon".into());
    }
    Ok(())
}
/// Swaps two existing directories in one step (`renamex_np` with
/// `RENAME_SWAP` on macOS, `renameat2` with `RENAME_EXCHANGE` on Linux).
#[cfg(unix)]
pub(crate) fn exchange(first: &Path, second: &Path) -> std::io::Result<()> {
    use rustix::fs::{renameat_with, RenameFlags, CWD};
    renameat_with(CWD, first, CWD, second, RenameFlags::EXCHANGE).map_err(std::io::Error::from)
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;
    use crate::setup::runtime::SystemCommandRunner;

    #[test]
    fn the_system_tool_reads_a_signed_profile_and_refuses_a_changed_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name).to_string_lossy().into_owned();
        let plist = "<plist version=\"1.0\"><dict/></plist>\n";
        fs::write(path("profile.plist"), plist).unwrap();
        let mut runner = SystemCommandRunner;
        let mut openssl = |args: &[&str]| {
            let args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
            run(&mut runner, "openssl", &args).unwrap();
        };
        openssl(&[
            "req",
            "-x509",
            "-newkey",
            "rsa:2048",
            "-nodes",
            "-subj",
            "/CN=test",
            "-days",
            "2",
            "-keyout",
            &path("key.pem"),
            "-out",
            &path("cert.pem"),
        ]);
        openssl(&[
            "smime",
            "-sign",
            "-binary",
            "-nodetach",
            "-outform",
            "DER",
            "-signer",
            &path("cert.pem"),
            "-inkey",
            &path("key.pem"),
            "-in",
            &path("profile.plist"),
            "-out",
            &path("profile.der"),
        ]);
        let profile = dir.path().join("profile.der");
        assert_eq!(decode_profile(&profile, &mut runner).unwrap(), plist);

        let mut bytes = fs::read(&profile).unwrap();
        let at = bytes.windows(4).position(|part| part == b"dict").unwrap();
        bytes[at] = b'D';
        fs::write(&profile, bytes).unwrap();
        decode_profile(&profile, &mut runner).unwrap_err();
    }
}
