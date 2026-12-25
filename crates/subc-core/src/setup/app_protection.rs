//! The one Linux setting that keeps programs of one account from looking into each
//! other: `kernel.yama.ptrace_scope`. With 0, any of them may read and change a
//! running one. So the vault gives its keys to no command, and the service
//! recognizes no Alfonso, because whatever it approves could come from another
//! program. Debian and Red Hat start with 0.

/// Whether this computer keeps other programs from looking into a running one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Protection {
    /// It does, or this isn't Linux.
    On,
    Off,
    /// The kernel has no such setting, so nothing can turn it on.
    Unavailable,
}

/// What became of the setting after it was changed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Changed {
    Lasting,
    /// Linux took the change, and the value is still 0.
    StillOff,
    /// It is on now, and this file turns it off at the next start.
    UntilRestart(std::path::PathBuf),
}

/// CortexKit's own file. Its number puts it behind the systems' own defaults
/// (`10-…` and `50-…`) and before what an administrator adds at the end.
pub const FILE: &str = "/etc/sysctl.d/60-cortexkit.conf";
#[cfg(target_os = "linux")]
const COMMENT: &str =
    "# Written by CortexKit, so that no program can look into another one that runs.";
#[cfg(target_os = "linux")]
const LINE: &str = "kernel.yama.ptrace_scope = 1";

/// Whether there is an installed Alfonso, which needs the setting, too.
pub fn app_is_installed() -> bool {
    #[cfg(target_os = "linux")]
    return cortexkit_release_index::linux::LinuxPaths::from_env()
        .is_ok_and(|paths| paths.app_install_path().is_file());
    #[cfg(not(target_os = "linux"))]
    false
}

pub fn read() -> Protection {
    #[cfg(target_os = "linux")]
    return linux::root().map_or(Protection::On, |root| linux::read(&root));
    #[cfg(not(target_os = "linux"))]
    Protection::On
}

/// Read the setting back after changing it, and look whether it lasts.
pub fn after_change() -> Changed {
    #[cfg(target_os = "linux")]
    return linux::root().map_or(Changed::Lasting, |root| linux::after_change(&root));
    #[cfg(not(target_os = "linux"))]
    Changed::Lasting
}

/// Whether a file of the system is on this computer.
#[cfg(target_os = "linux")]
pub(super) fn is_there(path: &str) -> bool {
    linux::root().is_some_and(|root| linux::under(&root, path).exists())
}

#[cfg(target_os = "linux")]
pub(super) use linux::{administrator_command, root, script, SCRIPT};

#[cfg(target_os = "linux")]
mod linux {
    use std::{
        collections::BTreeMap,
        ffi::{OsStr, OsString},
        fs,
        path::{Path, PathBuf},
    };

    use super::{Changed, Protection, COMMENT, FILE, LINE};

    const KEY: &str = "kernel.yama.ptrace_scope";
    const VALUE: &str = "/proc/sys/kernel/yama/ptrace_scope";
    /// Where systemd looks at each start. A file in an earlier folder replaces
    /// one with the same name in a later one; then all are read by name.
    const FOLDERS: [&str; 5] = [
        "/etc/sysctl.d",
        "/run/sysctl.d",
        "/usr/local/lib/sysctl.d",
        "/usr/lib/sysctl.d",
        "/lib/sysctl.d",
    ];

    /// The folder that holds `/etc` and `/proc`. `None` in a test that says
    /// nothing about them: its result must not depend on this computer.
    pub(in crate::setup) fn root() -> Option<PathBuf> {
        #[cfg(feature = "test-support")]
        if let Some(root) = std::env::var_os("CK_TEST_SYSTEM_ROOT") {
            return Some(root.into());
        }
        #[cfg(feature = "test-support")]
        if std::env::var_os("CK_TEST_OPERATOR_PROMPT").is_some() {
            return None;
        }
        Some("/".into())
    }

    pub(super) fn under(root: &Path, path: &str) -> PathBuf {
        root.join(path.trim_start_matches('/'))
    }

    pub(super) fn read(root: &Path) -> Protection {
        let value = fs::read_to_string(under(root, VALUE)).ok();
        match value.and_then(|value| value.trim().parse::<u32>().ok()) {
            None => Protection::Unavailable,
            Some(0) => Protection::Off,
            Some(_) => Protection::On,
        }
    }

    pub(super) fn after_change(root: &Path) -> Changed {
        if read(root) != Protection::On {
            return Changed::StillOff;
        }
        match at_the_next_start(root) {
            Some((file, 0)) => Changed::UntilRestart(file),
            _ => Changed::Lasting,
        }
    }

    /// The file that has the last word about the setting, and its value.
    fn at_the_next_start(root: &Path) -> Option<(PathBuf, u32)> {
        let mut files = BTreeMap::<OsString, PathBuf>::new();
        for folder in FOLDERS {
            for entry in fs::read_dir(under(root, folder)).into_iter().flatten() {
                let Ok(entry) = entry else { continue };
                if Path::new(&entry.file_name()).extension() == Some(OsStr::new("conf")) {
                    let path = Path::new(folder).join(entry.file_name());
                    files.entry(entry.file_name()).or_insert(path);
                }
            }
        }
        let value_in = |path: PathBuf| {
            let text = fs::read(root.join(path.strip_prefix("/").ok()?)).ok()?;
            let value = last_value(&String::from_utf8_lossy(&text))?;
            Some((path, value))
        };
        files.into_values().filter_map(value_in).next_back()
    }

    /// systemd also takes `/` between the words of a key, and a `-` before it
    /// for a setting that may fail.
    fn last_value(text: &str) -> Option<u32> {
        text.lines()
            .filter_map(|line| line.trim().split_once('='))
            .filter(|(key, _)| {
                let key = key.trim().trim_start_matches('-').replace('/', ".");
                key == KEY
            })
            .filter_map(|(_, value)| value.trim().parse().ok())
            .next_back()
    }

    /// Run by the administrator, so that one password is enough for the rule of
    /// "Verify it's you" ($1, written to $2, or empty) and the setting: the file
    /// ($3) with its content ($5), and the value that counts now ($4). Without the
    /// last three it does only the rule. What follows them is for the packages:
    /// install_packages.sh. They come last, so that a missing network doesn't keep
    /// the first two from being done.
    ///
    /// The rule comes as text, not as a file to copy. Any program of this account
    /// could exchange such a file while Linux waits for the password, and its
    /// own rule would then count for the whole computer.
    ///
    /// `$$` is this shell's number: two scripts that run at the same time must not
    /// write into the same file.
    pub(in crate::setup) const SCRIPT: &str = concat!(
        r#"# CortexKit Setup turns on
set -e
umask 022
if [ -n "$1" ]; then printf '%s' "$1" >"$2.new.$$" && mv -f "$2.new.$$" "$2" || { rm -f "$2.new.$$"; exit 1; }; fi
if [ -n "${3-}" ]; then
  mkdir -p "${3%/*}"
  printf '%s' "$5" >"$3"
  echo 1 >"$4"
fi
"#,
        include_str!("install_packages.sh")
    );

    /// The arguments of [`SCRIPT`] behind `$2`.
    pub(in crate::setup) fn script(root: &Path) -> [OsString; 3] {
        [
            under(root, FILE).into(),
            under(root, VALUE).into(),
            format!("{COMMENT}\n{LINE}\n").into(),
        ]
    }

    /// The same for a person or a script to paste: one line, which `sh`, `bash`,
    /// `zsh` and `fish` read alike.
    pub(in crate::setup) fn administrator_command() -> String {
        format!("printf '%s\\n' '{COMMENT}' '{LINE}' | sudo tee {FILE} && sudo sysctl -p {FILE}")
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::process::Command;

        struct Computer(tempfile::TempDir);

        impl Computer {
            fn with_value(value: &str) -> Self {
                let computer = Self(tempfile::tempdir().unwrap());
                computer.write(VALUE, value);
                computer
            }

            fn root(&self) -> &Path {
                self.0.path()
            }

            fn write(&self, path: &str, text: &str) {
                let path = under(self.root(), path);
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(path, text).unwrap();
            }

            fn change(&self) {
                let status = Command::new("/bin/sh")
                    .args(["-c", SCRIPT, "sh", "", ""])
                    .args(script(self.root()))
                    .status()
                    .unwrap();
                assert!(status.success());
            }
        }

        #[test]
        fn the_setting_is_read_from_the_kernel() {
            for (value, expected) in [
                ("0\n", Protection::Off),
                ("1\n", Protection::On),
                ("3\n", Protection::On),
                ("?\n", Protection::Unavailable),
            ] {
                assert_eq!(read(Computer::with_value(value).root()), expected);
            }
            let without = tempfile::tempdir().unwrap();
            assert_eq!(read(without.path()), Protection::Unavailable);
        }

        /// The very script that runs as administrator, in a folder of this test.
        #[test]
        fn the_change_writes_one_file_and_one_value() {
            let computer = Computer::with_value("0\n");
            let foreign = "# somebody else's\nkernel.sysrq = 0\n";
            computer.write("/etc/sysctl.d/50-other.conf", foreign);
            computer.write(
                "/usr/lib/sysctl.d/10-default-yama-scope.conf",
                &format!("{KEY} = 0\n"),
            );
            computer.change();
            assert_eq!(read(computer.root()), Protection::On);
            assert_eq!(after_change(computer.root()), Changed::Lasting);
            let text = |path| fs::read_to_string(under(computer.root(), path)).unwrap();
            assert_eq!(text(FILE), format!("{COMMENT}\n{LINE}\n"));
            assert_eq!(text("/etc/sysctl.d/50-other.conf"), foreign);
            let folder = fs::read_dir(under(computer.root(), "/etc/sysctl.d")).unwrap();
            assert_eq!(folder.count(), 2);
        }

        #[test]
        fn the_rule_is_written_whole_and_everybody_can_read_it() {
            use std::os::unix::fs::PermissionsExt;
            let computer = Computer::with_value("0\n");
            let rule = under(computer.root(), "/actions/io.cortexkit.test.policy");
            computer.write("/actions/io.cortexkit.test.policy", "an older rule");
            let text = "<policy>\n  %s \\n 'quoted' \"$HOME\"\n</policy>\n";
            // polkit reads the file with an account of its own.
            let status = Command::new("/bin/sh")
                .args([
                    "-c",
                    "umask 077; exec /bin/sh \"$@\"",
                    "sh",
                    "-c",
                    SCRIPT,
                    "sh",
                ])
                .arg(text)
                .arg(&rule)
                .status()
                .unwrap();
            assert!(status.success());
            assert_eq!(fs::read_to_string(&rule).unwrap(), text);
            assert_eq!(
                fs::metadata(&rule).unwrap().permissions().mode() & 0o777,
                0o644
            );
            assert_eq!(fs::read_dir(rule.parent().unwrap()).unwrap().count(), 1);
            assert_eq!(read(computer.root()), Protection::Off);
        }

        /// Two setups can be allowed at the same time. What the other one is still
        /// writing isn't this one's.
        #[test]
        fn another_script_that_writes_the_same_rule_is_left_alone() {
            let computer = Computer::with_value("0\n");
            let rule = under(computer.root(), "/actions/io.cortexkit.test.policy");
            computer.write("/actions/io.cortexkit.test.policy.new", "<pol");
            computer.write("/actions/io.cortexkit.test.policy.new.1", "<pol");
            let status = Command::new("/bin/sh")
                .args(["-c", SCRIPT, "sh", "<policy/>"])
                .arg(&rule)
                .status()
                .unwrap();
            assert!(status.success());
            assert_eq!(fs::read_to_string(&rule).unwrap(), "<policy/>");
            for other in ["new", "new.1"] {
                let other = rule.with_extension(format!("policy.{other}"));
                assert_eq!(fs::read_to_string(other).unwrap(), "<pol");
            }
            assert_eq!(fs::read_dir(rule.parent().unwrap()).unwrap().count(), 3);
        }

        #[test]
        fn a_later_file_that_turns_it_off_again_is_named() {
            for (path, text, lasting) in [
                (
                    "/etc/sysctl.d/99-debug.conf",
                    "kernel.yama.ptrace_scope=0",
                    false,
                ),
                (
                    "/usr/lib/sysctl.d/99-debug.conf",
                    "-kernel/yama/ptrace_scope = 0",
                    false,
                ),
                (
                    "/etc/sysctl.d/99-debug.conf",
                    "kernel.yama.ptrace_scope = 2",
                    true,
                ),
                (
                    "/etc/sysctl.d/99-debug.conf",
                    "#kernel.yama.ptrace_scope = 0",
                    true,
                ),
                (
                    "/etc/sysctl.d/99-debug.txt",
                    "kernel.yama.ptrace_scope = 0",
                    true,
                ),
                (
                    "/etc/sysctl.d/10-first.conf",
                    "kernel.yama.ptrace_scope = 0",
                    true,
                ),
            ] {
                let computer = Computer::with_value("0\n");
                computer.write(path, text);
                computer.change();
                let expected = if lasting {
                    Changed::Lasting
                } else {
                    Changed::UntilRestart(path.into())
                };
                assert_eq!(after_change(computer.root()), expected, "{path}: {text}");
            }
        }

        #[test]
        fn a_file_of_the_same_name_in_etc_replaces_the_systems_one() {
            let computer = Computer::with_value("0\n");
            computer.write(
                "/usr/lib/sysctl.d/99-debug.conf",
                "kernel.yama.ptrace_scope = 0",
            );
            computer.write("/etc/sysctl.d/99-debug.conf", "");
            computer.change();
            assert_eq!(after_change(computer.root()), Changed::Lasting);
        }

        #[test]
        fn a_value_that_did_not_change_is_no_success() {
            let computer = Computer::with_value("0\n");
            computer.write(FILE, LINE);
            assert_eq!(after_change(computer.root()), Changed::StillOff);
        }

        #[test]
        fn the_pasted_command_needs_nothing_that_fish_reads_differently() {
            let command = administrator_command();
            assert_eq!(command.lines().count(), 1);
            assert!(!command.contains(['$', '"', '`', '(']));
            // Each quoted word ends where it should.
            assert_eq!(command.matches('\'').count(), 6);
            assert!(
                command.contains(" | sudo tee /etc/sysctl.d/60-cortexkit.conf && sudo sysctl -p ")
            );
        }
    }
}
