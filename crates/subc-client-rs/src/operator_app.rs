//! Installed-daemon discovery from OS facts: Unix account and runtime locations,
//! or the profile folder Windows records for the account, without environment input.

use std::{error::Error, fmt, path::PathBuf};

/// The installed daemon's path could not be resolved without environment input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OperatorAppPathError {
    pub os: &'static str,
    pub reason: String,
}

impl fmt::Display for OperatorAppPathError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "cannot resolve installed daemon path on {}: {}",
            self.os, self.reason
        )
    }
}

impl Error for OperatorAppPathError {}

fn path_error(reason: impl Into<String>) -> OperatorAppPathError {
    OperatorAppPathError {
        os: std::env::consts::OS,
        reason: reason.into(),
    }
}

/// Resolve the installed daemon's connection-file candidates using OS facts only.
///
/// This is its own discovery policy, separate from
/// [`subc_transport::connection_file::discovery_candidates`]: it builds
/// candidates from account information and OS APIs and reads no environment
/// variable. On macOS and Linux it also looks where the definition of the
/// installed service says that the service keeps its data, before the usual
/// folder.
///
/// - macOS: the home directory from the password database, joined with
///   `.local/share/cortexkit/run/subc-connection.json`, then Darwin's per-user
///   temporary directory's `subc-<uid>.connection.json`.
/// - Linux: `/run/user/<uid>/subc-connection.json`, then the same
///   password-database home path.
/// - Windows: only `<profile>\AppData\Local\cortexkit\run\subc-connection.json`,
///   where `<profile>` is the profile folder Windows records for the account
///   (`subc_os::profile_dir`). The daemon attempts to publish that file when
///   its connection file falls back to the temporary directory.
///
/// A failed OS lookup returns a typed error. No connection files are read.
pub fn operator_app_candidates() -> Result<Vec<PathBuf>, OperatorAppPathError> {
    platform_candidates()
}

/// Resolve the first existing installed-daemon connection-file candidate, or
/// the first candidate if none exists, without reading environment variables.
///
/// Uses [`operator_app_candidates`] in order. This only checks existence, not
/// ownership or file contents; [`crate::SubcConsumer::connect_operator_app`]
/// checks ownership on every connection attempt before reading the file.
pub fn operator_app_path() -> Result<PathBuf, OperatorAppPathError> {
    let candidates = operator_app_candidates()?;
    Ok(first_existing_candidate(&candidates).to_path_buf())
}

fn first_existing_candidate(candidates: &[PathBuf]) -> &std::path::Path {
    candidates
        .iter()
        .find(|path| path.exists())
        .unwrap_or(&candidates[0])
}

pub(crate) fn owned_candidate(candidates: &[PathBuf]) -> &std::path::Path {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let uid = subc_os::effective_uid();
        owned_candidate_with(candidates, |_, meta| meta.uid() == uid)
    }
    #[cfg(not(unix))]
    {
        &candidates[0]
    }
}

#[cfg(unix)]
fn owned_candidate_with(
    candidates: &[PathBuf],
    is_owner: impl Fn(&std::path::Path, &std::fs::Metadata) -> bool,
) -> &std::path::Path {
    use std::os::unix::fs::PermissionsExt;
    // This preselection only skips missing or untrusted candidates. Transport
    // rechecks the opened inode before reading, so a path replacement cannot
    // bypass its owner check. Once selected, parse or dial errors must not fall
    // through to a different daemon.
    candidates
        .iter()
        .find(|path| {
            std::fs::metadata(path)
                .is_ok_and(|meta| is_owner(path, &meta) && meta.permissions().mode() & 0o077 == 0)
        })
        .unwrap_or(&candidates[0])
}

#[cfg(target_os = "macos")]
fn platform_candidates() -> Result<Vec<PathBuf>, OperatorAppPathError> {
    let home = subc_os::real_user_home_dir().map_err(|error| path_error(error.to_string()))?;
    let temp = subc_os::darwin_user_temp_dir().map_err(|error| path_error(error.to_string()))?;
    Ok(with_other_data_home(
        &home,
        macos_candidates(
            &home,
            &temp,
            &subc_transport::connection_file::user_connection_token(),
        ),
    ))
}

#[cfg(target_os = "linux")]
fn platform_candidates() -> Result<Vec<PathBuf>, OperatorAppPathError> {
    let home = subc_os::real_user_home_dir().map_err(|error| path_error(error.to_string()))?;
    Ok(with_other_data_home(
        &home,
        linux_candidates(
            &home,
            &subc_transport::connection_file::user_connection_token(),
        ),
    ))
}

/// Adds the file of a service that `ck setup` installed with another data home,
/// before the one in the usual data home.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn with_other_data_home(home: &std::path::Path, mut candidates: Vec<PathBuf>) -> Vec<PathBuf> {
    if let Some(data) = subc_transport::ServiceHomes::installed(home, None).data {
        let usual = candidates.iter().position(|path| path.starts_with(home));
        candidates.insert(
            usual.unwrap_or(candidates.len()),
            subc_transport::connection_file::run_dir(&data)
                .join(subc_transport::CONNECTION_FILE_NAME),
        );
    }
    candidates
}

#[cfg(any(target_os = "macos", test))]
pub(crate) fn macos_candidates(
    home: &std::path::Path,
    temp: &std::path::Path,
    uid: &str,
) -> Vec<PathBuf> {
    vec![
        home.join(".local/share/cortexkit/run/subc-connection.json"),
        temp.join(format!("subc-{uid}.connection.json")),
    ]
}

#[cfg(any(target_os = "linux", test))]
fn linux_candidates(home: &std::path::Path, uid: &str) -> Vec<PathBuf> {
    vec![
        PathBuf::from(format!("/run/user/{uid}/subc-connection.json")),
        home.join(".local/share/cortexkit/run/subc-connection.json"),
    ]
}

#[cfg(target_os = "windows")]
fn platform_candidates() -> Result<Vec<PathBuf>, OperatorAppPathError> {
    // Resolve the account's recorded profile directly, never through a shell
    // folder value that expands the environment, then append the fixed suffix.
    // Never guess the daemon's environment-derived temporary filename.
    let base = subc_os::profile_dir().map_err(|error| path_error(error.to_string()))?;
    Ok(windows_candidates(&base))
}

#[cfg(any(windows, test))]
fn windows_candidates(base: &std::path::Path) -> Vec<PathBuf> {
    vec![base
        .join("AppData")
        .join("Local")
        .join("cortexkit")
        .join("run")
        .join("subc-connection.json")]
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
fn platform_candidates() -> Result<Vec<PathBuf>, OperatorAppPathError> {
    Err(path_error(
        "no environment-free installed daemon location is defined for this OS",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    #[test]
    fn macos_candidate_order_from_os_facts() {
        assert_eq!(
            macos_candidates(
                std::path::Path::new("/Users/operator"),
                std::path::Path::new("/darwin/temp"),
                "501"
            ),
            vec![
                PathBuf::from("/Users/operator/.local/share/cortexkit/run/subc-connection.json"),
                PathBuf::from("/darwin/temp/subc-501.connection.json"),
            ]
        );
    }

    #[test]
    fn linux_candidate_order_from_os_facts() {
        assert_eq!(
            linux_candidates(std::path::Path::new("/home/operator"), "1001"),
            vec![
                PathBuf::from("/run/user/1001/subc-connection.json"),
                PathBuf::from("/home/operator/.local/share/cortexkit/run/subc-connection.json"),
            ]
        );
    }

    #[test]
    fn windows_candidates_from_os_facts() {
        let base = std::path::Path::new("C:/Users/operator");
        assert_eq!(
            windows_candidates(base),
            vec![PathBuf::from(
                "C:/Users/operator/AppData/Local/cortexkit/run/subc-connection.json"
            )]
        );
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn candidates_include_the_data_home_in_the_service_definition() {
        let home = cortexkit_test_support::ScratchDir::new("operator-data-home");
        let candidates = || {
            if cfg!(target_os = "macos") {
                macos_candidates(home.path(), std::path::Path::new("/darwin/temp"), "501")
            } else {
                linux_candidates(home.path(), "1001")
            }
        };
        assert_eq!(
            with_other_data_home(home.path(), candidates()),
            candidates()
        );

        let (definition, text) = if cfg!(target_os = "macos") {
            (
                "Library/LaunchAgents/cortexkit.subc.plist",
                "<plist><dict><key>EnvironmentVariables</key><dict><key>XDG_DATA_HOME</key><string>/other/data</string></dict></dict></plist>",
            )
        } else {
            (
                ".config/systemd/user/cortexkit-subc.service",
                "[Service]\nEnvironment=\"XDG_DATA_HOME=/other/data\"\n",
            )
        };
        let definition = home.join(definition);
        std::fs::create_dir_all(definition.parent().unwrap()).unwrap();
        std::fs::write(definition, text).unwrap();

        let mut expected = candidates();
        expected.insert(
            usize::from(cfg!(target_os = "linux")),
            PathBuf::from("/other/data/cortexkit/run/subc-connection.json"),
        );
        assert_eq!(with_other_data_home(home.path(), candidates()), expected);
    }

    #[test]
    fn path_uses_first_existing_candidate_or_first_when_none_exist() {
        let dir = cortexkit_test_support::ScratchDir::new("operator-path");
        let candidates = macos_candidates(&dir.join("home"), &dir.join("temp"), "501");
        assert_eq!(first_existing_candidate(&candidates), candidates[0]);
        std::fs::create_dir_all(candidates[1].parent().unwrap()).unwrap();
        std::fs::write(&candidates[1], b"connection file").unwrap();
        assert_eq!(first_existing_candidate(&candidates), candidates[1]);
        std::fs::create_dir_all(candidates[0].parent().unwrap()).unwrap();
        std::fs::write(&candidates[0], b"connection file").unwrap();
        assert_eq!(first_existing_candidate(&candidates), candidates[0]);
    }

    #[cfg(unix)]
    #[test]
    fn foreign_owned_home_rung_is_skipped() {
        use cortexkit_test_support::ScratchDir;
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let dir = ScratchDir::new("operator-owner");
        let candidates = macos_candidates(&dir.join("home"), &dir.join("temp"), "501");
        for path in &candidates {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, b"connection file").unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        let expected_uid = std::fs::metadata(&candidates[1]).unwrap().uid();
        let selected = owned_candidate_with(&candidates, |path, meta| {
            let owner = if path == candidates[0] {
                expected_uid.wrapping_add(1)
            } else {
                meta.uid()
            };
            owner == expected_uid
        });
        assert_eq!(selected, candidates[1]);
        assert_eq!(owned_candidate(&candidates), candidates[0]);
    }

    #[test]
    fn operator_app_path_ignores_environment() {
        const PROBE: &str = "SUBC_OPERATOR_PATH_PROBE";
        const MARKER: &str = "operator-app-path=";
        const VARIABLES: &[&str] = &[
            "SUBC_CONNECTION_FILE",
            "XDG_RUNTIME_DIR",
            "HOME",
            "TMPDIR",
            "LOCALAPPDATA",
            "USERPROFILE",
            "HOMEDRIVE",
            "HOMEPATH",
            "SystemDrive",
            "USER",
            "USERNAME",
            "TMP",
            "TEMP",
        ];
        if std::env::var_os(PROBE).is_some() {
            let result = operator_app_candidates();
            #[cfg(any(target_os = "macos", target_os = "linux", windows))]
            assert!(
                result.is_ok(),
                "OS path resolution must succeed: {result:?}"
            );
            if let Ok(paths) = &result {
                assert!(paths.iter().all(|path| path.is_absolute()), "{paths:?}");
                let path = operator_app_path().unwrap();
                assert_eq!(
                    &path,
                    paths.iter().find(|path| path.exists()).unwrap_or(&paths[0])
                );
            }
            // libtest may have already printed the test name on the current line.
            println!("\n{MARKER}{result:?}");
            return;
        }

        let run = |hostile: bool| {
            let mut child = Command::new(std::env::current_exe().unwrap());
            child
                .args([
                    "--exact",
                    "operator_app::tests::operator_app_path_ignores_environment",
                    "--nocapture",
                ])
                .env(PROBE, "1");
            for variable in VARIABLES {
                if hostile {
                    child.env(variable, "/untrusted/operator-app-must-ignore");
                } else {
                    child.env_remove(variable);
                }
            }
            let output = child.output().unwrap();
            assert!(output.status.success(), "{output:?}");
            let stdout = String::from_utf8(output.stdout).unwrap();
            assert!(stdout.contains("1 passed"), "path probe must run: {stdout}");
            stdout
                .lines()
                .find_map(|line| line.strip_prefix(MARKER))
                .expect("path probe must run in child")
                .to_owned()
        };
        assert_eq!(run(false), run(true));
    }
}
