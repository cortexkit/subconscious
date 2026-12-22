//! What a confined program may never read, may never connect to, and may write
//! besides its own folders.
//!
//! Every function here is pure: it takes home folders, an environment lookup
//! and the resolved CortexKit folders, and returns paths. Nothing reads the
//! disk, and nothing depends on this module's callers, so the file can move to
//! a shared crate unchanged. Entries for both macOS and Linux are always
//! returned: a path from the other system simply never exists.
//!
//! A returned path may not exist yet. Callers must still deny it, because the
//! person can sign in somewhere while the confined program is running.

use std::{
    env,
    ffi::OsString,
    path::{Path, PathBuf},
};

/// Looks up one environment variable. `std::env::var_os` in production.
pub type Environment<'a> = &'a dyn Fn(&str) -> Option<OsString>;

/// Package caches a confined program may write, so that `npx`, `uvx`, `cargo`
/// and similar starters work without downloading everything on each start.
const PACKAGE_CACHES: &[&str] = &[
    ".cargo/registry",
    ".cargo/git",
    ".rustup/downloads",
    ".npm",
    ".bun/install/cache",
    ".cache/pip",
    ".cache/uv",
    ".cache/go-build",
    ".gradle/caches",
    ".m2/repository",
    "Library/Caches/pip",
    "Library/Caches/uv",
    "Library/Caches/go-build",
];

/// Keys, sign-ins and token files, relative to a home folder.
const PRIVATE_IN_HOME: &[&str] = &[
    // Keys and command-line sign-ins.
    ".ssh",
    ".gnupg",
    "Library/Keychains",
    ".aws",
    ".azure",
    ".netrc",
    ".docker/config.json",
    ".npmrc",
    ".pypirc",
    ".git-credentials",
    ".kube/config",
    // Browser profiles hold cookies and saved passwords.
    "Library/Cookies",
    "Library/Safari",
    "Library/Containers/com.apple.Safari",
    "Library/Application Support/Google/Chrome",
    "Library/Application Support/Chromium",
    "Library/Application Support/Microsoft Edge",
    "Library/Application Support/BraveSoftware",
    "Library/Application Support/Arc",
    "Library/Application Support/Firefox",
    ".mozilla",
    // Password managers and token files.
    ".password-store",
    "Library/Application Support/1Password",
    "Library/Group Containers/2BUA8C4S2C.com.1password",
    ".vault-token",
    ".terraform.d/credentials.tfrc.json",
    // Sign-ins of AI tools.
    ".codex/auth.json",
    ".claude/.credentials.json",
    ".claude.json",
    ".pi/agent/auth.json",
    ".gemini/oauth_creds.json",
];

/// The same kind of data under a settings folder: `~/.config`, and the folder
/// `XDG_CONFIG_HOME` names when that is set.
const PRIVATE_IN_CONFIG: &[&str] = &[
    "gcloud",
    "gh",
    "git/credentials",
    "google-chrome",
    "chromium",
    "microsoft-edge",
    "BraveSoftware",
    "op",
    "rclone/rclone.conf",
];

/// The same kind of data under a data folder: `~/.local/share`, and the folder
/// `XDG_DATA_HOME` names when that is set.
const PRIVATE_IN_DATA: &[&str] = &["opencode/auth.json"];

/// Variables that name a private file or folder directly.
const PRIVATE_PATH_VARIABLES: &[&str] = &[
    "GNUPGHOME",
    "GH_CONFIG_DIR",
    "CLOUDSDK_CONFIG",
    "AZURE_CONFIG_DIR",
    "AWS_CONFIG_FILE",
    "AWS_SHARED_CREDENTIALS_FILE",
];

/// Sockets the gpg agent and its helpers listen on inside a GnuPG folder.
const GPG_SOCKETS: &[&str] = &[
    "S.gpg-agent",
    "S.gpg-agent.ssh",
    "S.gpg-agent.extra",
    "S.gpg-agent.browser",
    "S.keyboxd",
    "S.scdaemon",
];

/// Variables that lead a program to an agent holding the person's keys. Remove
/// them from a confined program's environment.
pub const AGENT_VARIABLES: &[&str] = &["SSH_AUTH_SOCK", "SSH_AGENT_PID", "GPG_AGENT_INFO"];

/// Package caches under `home`.
pub fn package_caches(home: &Path) -> Vec<PathBuf> {
    joined(home, PACKAGE_CACHES).collect()
}

/// Files and folders a confined program may neither read nor write.
pub fn private_paths(homes: &[PathBuf], environment: Environment<'_>) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    for home in homes {
        paths.extend(joined(home, PRIVATE_IN_HOME));
        paths.extend(joined(&home.join(".config"), PRIVATE_IN_CONFIG));
        paths.extend(joined(&home.join(".local/share"), PRIVATE_IN_DATA));
    }
    if let Some(folder) = named_path(environment, "XDG_CONFIG_HOME") {
        paths.extend(joined(&folder, PRIVATE_IN_CONFIG));
    }
    if let Some(folder) = named_path(environment, "XDG_DATA_HOME") {
        paths.extend(joined(&folder, PRIVATE_IN_DATA));
    }
    if let Some(folder) = named_path(environment, "DOCKER_CONFIG") {
        paths.push(folder.join("config.json"));
    }
    paths.extend(
        PRIVATE_PATH_VARIABLES
            .iter()
            .filter_map(|name| named_path(environment, name)),
    );
    if let Some(list) = environment("KUBECONFIG") {
        paths.extend(env::split_paths(&list).filter(|path| path.is_absolute()));
    }
    sorted(paths)
}

/// Private files known only by how their names start: Cargo reads its token
/// from `credentials` or `credentials.toml`, and people keep backups beside it.
pub fn private_name_prefixes(homes: &[PathBuf], environment: Environment<'_>) -> Vec<PathBuf> {
    sorted(
        homes
            .iter()
            .map(|home| home.join(".cargo"))
            .chain(named_path(environment, "CARGO_HOME"))
            .map(|folder| folder.join("credentials"))
            .collect(),
    )
}

/// CortexKit's own data, settings and state folders: the ones the caller
/// resolved, and the default places in each home, so neither an override nor
/// its absence leaves a set of them readable.
pub fn cortexkit_folders(
    homes: &[PathBuf],
    environment: Environment<'_>,
    resolved: &[PathBuf],
) -> Vec<PathBuf> {
    let mut folders = resolved.to_vec();
    for home in homes {
        folders.extend(joined(
            home,
            &[
                ".local/share/cortexkit",
                ".config/cortexkit",
                ".local/state/cortexkit",
            ],
        ));
    }
    folders.extend(
        ["XDG_DATA_HOME", "XDG_CONFIG_HOME", "XDG_STATE_HOME"]
            .iter()
            .filter_map(|name| named_path(environment, name))
            .map(|folder| folder.join("cortexkit")),
    );
    sorted(folders)
}

/// Sockets a confined program may not connect to. An agent signs with a key
/// for whoever connects, and a container daemon runs programs outside the
/// sandbox, so denying reads of their files is not enough.
pub fn denied_sockets(
    homes: &[PathBuf],
    environment: Environment<'_>,
    cortexkit: &[PathBuf],
) -> Vec<PathBuf> {
    let mut sockets = vec![PathBuf::from("/var/run/docker.sock")];
    sockets.extend(named_path(environment, "SSH_AUTH_SOCK"));
    // `GPG_AGENT_INFO` is `<socket>:<pid>:<protocol>`.
    if let Some(info) = environment("GPG_AGENT_INFO") {
        sockets.extend(
            env::split_paths(&info)
                .next()
                .filter(|path| path.is_absolute()),
        );
    }
    for folder in homes
        .iter()
        .map(|home| home.join(".gnupg"))
        .chain(named_path(environment, "GNUPGHOME"))
    {
        sockets.extend(joined(&folder, GPG_SOCKETS));
    }
    for home in homes {
        sockets.extend(joined(
            home,
            &[
                ".1password/agent.sock",
                "Library/Group Containers/2BUA8C4S2C.com.1password/t/agent.sock",
                ".docker/run/docker.sock",
            ],
        ));
    }
    sockets.extend(
        runtime_folders(cortexkit)
            .into_iter()
            .map(|folder| folder.join("subc.sock")),
    );
    sorted(sockets)
}

/// Folders where any socket is denied, whatever its name: the ssh client and
/// the gpg agent choose names from their settings, and CortexKit's runtime
/// folder gains sockets over time.
pub fn socket_folders(
    homes: &[PathBuf],
    environment: Environment<'_>,
    cortexkit: &[PathBuf],
) -> Vec<PathBuf> {
    let mut folders = runtime_folders(cortexkit);
    for home in homes {
        folders.extend(joined(home, &[".ssh", ".gnupg"]));
    }
    folders.extend(named_path(environment, "GNUPGHOME"));
    sorted(folders)
}

/// CortexKit's runtime folders, where the daemon's local socket lives.
pub fn runtime_folders(cortexkit: &[PathBuf]) -> Vec<PathBuf> {
    cortexkit.iter().map(|folder| folder.join("run")).collect()
}

/// Whether a variable changes which code a program loads when it starts. The
/// sandbox launcher receives the confined program's environment before it has
/// applied the sandbox, so such a variable could run code outside it.
pub fn changes_program_loading(name: &str) -> bool {
    name.starts_with("LD_")
        || name.starts_with("DYLD_")
        || matches!(name, "GLIBC_TUNABLES" | "GCONV_PATH")
}

fn joined<'a>(folder: &'a Path, entries: &'a [&str]) -> impl Iterator<Item = PathBuf> + 'a {
    entries.iter().map(move |entry| folder.join(entry))
}

/// The absolute path a variable names. A relative one would mean a different
/// file for every program that reads it, so it names nothing here.
fn named_path(environment: Environment<'_>, name: &str) -> Option<PathBuf> {
    environment(name)
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
}

fn sorted(mut paths: Vec<PathBuf>) -> Vec<PathBuf> {
    paths.sort_unstable();
    paths.dedup();
    paths
}

#[cfg(test)]
mod tests {
    use super::*;

    fn absent(_: &str) -> Option<OsString> {
        None
    }

    #[test]
    fn private_paths_cover_every_home_and_each_kind_of_sign_in() {
        let homes = [PathBuf::from("/home/a"), PathBuf::from("/accounts/a")];
        let paths = private_paths(&homes, &absent);
        for home in &homes {
            for entry in [
                ".ssh",
                ".kube/config",
                ".config/gh",
                ".config/google-chrome",
                "Library/Application Support/Google/Chrome",
                "Library/Group Containers/2BUA8C4S2C.com.1password",
                ".config/op",
                ".claude.json",
                ".local/share/opencode/auth.json",
            ] {
                assert!(paths.contains(&home.join(entry)), "{entry} is readable");
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn overrides_add_places_and_never_remove_the_defaults() {
        let environment = |name: &str| {
            let value = match name {
                "XDG_CONFIG_HOME" => "/cfg",
                "XDG_DATA_HOME" => "/data",
                "XDG_STATE_HOME" => "/state",
                "GNUPGHOME" => "/gpg",
                "DOCKER_CONFIG" => "/docker",
                "KUBECONFIG" => "/k/one:relative:/k/two",
                "CARGO_HOME" => "/cargo",
                "AWS_CONFIG_FILE" => "relative/aws",
                "SSH_AUTH_SOCK" => "/agents/ssh",
                "GPG_AGENT_INFO" => "/agents/gpg:12:1",
                _ => return None,
            };
            Some(OsString::from(value))
        };
        let homes = [PathBuf::from("/home/a")];
        let paths = private_paths(&homes, &environment);
        for expected in [
            "/cfg/gh",
            "/cfg/op",
            "/data/opencode/auth.json",
            "/gpg",
            "/docker/config.json",
            "/k/one",
            "/k/two",
            "/home/a/.gnupg",
            "/home/a/.config/gh",
            "/home/a/.docker/config.json",
        ] {
            assert!(paths.contains(&PathBuf::from(expected)), "{expected}");
        }
        assert!(paths.iter().all(|path| path.is_absolute()));
        assert_eq!(
            private_name_prefixes(&homes, &environment),
            [
                PathBuf::from("/cargo/credentials"),
                PathBuf::from("/home/a/.cargo/credentials"),
            ]
        );

        let folders = cortexkit_folders(&homes, &environment, &["/resolved/cortexkit".into()]);
        for expected in [
            "/resolved/cortexkit",
            "/data/cortexkit",
            "/cfg/cortexkit",
            "/state/cortexkit",
            "/home/a/.local/share/cortexkit",
            "/home/a/.config/cortexkit",
            "/home/a/.local/state/cortexkit",
        ] {
            assert!(folders.contains(&PathBuf::from(expected)), "{expected}");
        }

        let sockets = denied_sockets(&homes, &environment, &folders);
        for expected in [
            "/agents/ssh",
            "/agents/gpg",
            "/gpg/S.gpg-agent",
            "/home/a/.gnupg/S.gpg-agent.ssh",
            "/data/cortexkit/run/subc.sock",
        ] {
            assert!(sockets.contains(&PathBuf::from(expected)), "{expected}");
        }
        assert!(
            socket_folders(&homes, &environment, &folders).contains(&"/state/cortexkit/run".into())
        );
    }

    #[test]
    fn loader_variables_are_recognised_without_catching_ordinary_ones() {
        for name in ["LD_PRELOAD", "DYLD_INSERT_LIBRARIES", "GLIBC_TUNABLES"] {
            assert!(changes_program_loading(name), "{name}");
        }
        for name in ["PATH", "NODE_OPTIONS", "OLD_VALUE"] {
            assert!(!changes_program_loading(name), "{name}");
        }
    }
}
