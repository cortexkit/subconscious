//! Which programs run on this computer, by their paths.
//!
//! This answers whether an app is still open before its files are replaced. A
//! process whose path the system hides is listed with the names it goes by, so
//! that a caller never takes "unknown" for "not running".

use std::{io, path::PathBuf};

/// A live process.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunningProgram {
    pub pid: u32,
    /// The file it runs. `None` when the system hides it, or when the program
    /// was started from memory and has no file.
    pub path: Option<PathBuf>,
    /// The names it goes by. Linux cuts one of them to 15 bytes.
    pub names: Vec<String>,
}

impl RunningProgram {
    /// Whether this process goes by the program name `name`. Only useful when
    /// its path is unknown: any program can call itself anything.
    pub fn is_named(&self, name: &str) -> bool {
        if cfg!(windows) {
            return self.names.iter().any(|own| own.eq_ignore_ascii_case(name));
        }
        // Linux may have cut the only name there is.
        let cut = |own: &String| own.len() == 15 && name.starts_with(own.as_str());
        self.names.iter().any(|own| own == name)
            || (cfg!(target_os = "linux") && matches!(&self.names[..], [own] if cut(own)))
    }
}

/// Every process of this account and, where the system shows them, of others.
/// Linux can be set up (`hidepid`) to leave out processes that protect their
/// memory.
/// Processes that have ended but weren't collected by their parent don't count.
pub fn running_programs() -> io::Result<Vec<RunningProgram>> {
    platform::list()
}

#[cfg(target_os = "linux")]
mod platform {
    use super::RunningProgram;
    use std::{
        fs, io,
        os::unix::ffi::OsStrExt as _,
        path::{Path, PathBuf},
    };

    pub(super) fn list() -> io::Result<Vec<RunningProgram>> {
        let user = crate::effective_uid();
        let mut programs = Vec::new();
        for entry in fs::read_dir("/proc")? {
            let Ok(entry) = entry else { continue };
            let pid = entry
                .file_name()
                .to_str()
                .and_then(|name| name.parse().ok());
            programs.extend(pid.and_then(|pid| program(&entry.path(), pid, user)));
        }
        Ok(programs)
    }

    /// `None` for a process that ended, or that belongs to another account.
    fn program(process: &Path, pid: u32, user: u32) -> Option<RunningProgram> {
        // The owner of these files is root for a process that protects its
        // memory, so the account comes from the status text.
        let status = fs::read_to_string(process.join("status")).ok()?;
        if ended(&status) {
            return None;
        }
        let field = |name| field(&status, name);
        let mut accounts = field("Uid:")?.split_whitespace();
        if !accounts.any(|account| account.parse() == Ok(user)) {
            return None;
        }
        let mut names = Vec::new();
        names.extend(field("Name:").map(str::to_owned));
        let arguments = fs::read(process.join("cmdline")).unwrap_or_default();
        let program = arguments
            .split(|byte| *byte == 0)
            .next()
            .unwrap_or_default();
        names.extend(file_name(Path::new(std::ffi::OsStr::from_bytes(program))));
        let path = match fs::read_link(process.join("exe")) {
            Ok(path) => Some(path),
            // An ending process loses its program a moment before its state says so.
            Err(error) if error.kind() == io::ErrorKind::NotFound => return None,
            // Linux refuses for a protected process, and also for one that ended
            // and was collected since its status was read.
            Err(_) => {
                let status = fs::read_to_string(process.join("status")).ok()?;
                if ended(&status) {
                    return None;
                }
                None
            }
        };
        let path = path.and_then(|path| {
            let text = path.as_os_str().as_bytes();
            let text = text.strip_suffix(b" (deleted)").unwrap_or(text);
            // A sealed copy in memory shows up under a path that isn't a file.
            if let Some(name) = text.strip_prefix(b"/memfd:") {
                names.push(String::from_utf8_lossy(name).into_owned());
                return None;
            }
            Some(PathBuf::from(std::ffi::OsStr::from_bytes(text)))
        });
        Some(RunningProgram { pid, path, names })
    }

    fn field<'a>(status: &'a str, name: &str) -> Option<&'a str> {
        status
            .lines()
            .find_map(|line| line.strip_prefix(name))
            .map(str::trim)
    }

    /// Its parent hasn't collected it yet, or the status has no state at all.
    fn ended(status: &str) -> bool {
        field(status, "State:").is_none_or(|state| state.starts_with(['Z', 'X']))
    }

    fn file_name(path: &Path) -> Option<String> {
        Some(path.file_name()?.to_string_lossy().into_owned())
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use super::RunningProgram;
    use std::io;

    pub(super) fn list() -> io::Result<Vec<RunningProgram>> {
        let pids = crate::socket_peer::process_ids()
            .ok_or_else(|| io::Error::other("the system did not list its processes"))?;
        Ok(pids
            .into_iter()
            .filter(|pid| *pid > 0)
            .filter_map(|pid| {
                let path = crate::socket_peer::program_path(pid);
                let name = crate::process_tree::program_name(pid as u32);
                // Neither: the process has ended.
                (path.is_some() || !name.is_empty()).then(|| RunningProgram {
                    pid: pid as u32,
                    path,
                    names: vec![name],
                })
            })
            .collect())
    }
}

#[cfg(windows)]
mod platform {
    use super::RunningProgram;
    use std::io;

    pub(super) fn list() -> io::Result<Vec<RunningProgram>> {
        Ok(crate::windows::process_entries()?
            .into_iter()
            .filter_map(|(pid, _, name, _)| {
                let path = crate::socket_peer::program_path(pid);
                // A program that is just ending is still listed, but its path is
                // gone. It would count by its name alone, wherever its file is.
                if path.is_none() && crate::windows::has_ended(pid) {
                    return None;
                }
                Some(RunningProgram {
                    pid,
                    path,
                    names: vec![name],
                })
            })
            .collect())
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
mod platform {
    pub(super) fn list() -> std::io::Result<Vec<super::RunningProgram>> {
        Err(std::io::ErrorKind::Unsupported.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn this_process_is_listed_under_its_own_path() {
        let own = running_programs()
            .unwrap()
            .into_iter()
            .find(|program| program.pid == std::process::id())
            .expect("this process runs");
        let expected = std::env::current_exe().unwrap().canonicalize().unwrap();
        assert_eq!(own.path.unwrap().canonicalize().unwrap(), expected);
    }

    #[test]
    fn a_hidden_program_is_recognized_by_a_name_the_system_may_have_cut() {
        let hidden = |name: &str| RunningProgram {
            pid: 1,
            path: None,
            names: vec![name.into()],
        };
        assert!(hidden("alfonso-desktop").is_named("alfonso-desktop"));
        assert!(!hidden("alfonso").is_named("alfonso-desktop"));
        assert_eq!(
            hidden("alfonso-desktop").is_named("alfonso-desktop-pdf"),
            cfg!(target_os = "linux")
        );
        // With its whole name known, the cut one doesn't count.
        let mut app = hidden("alfonso-desktop");
        app.names.push("alfonso-desktop".into());
        assert!(!app.is_named("alfonso-desktop-pdf"));
        assert_eq!(hidden("ALFONSO.EXE").is_named("Alfonso.exe"), cfg!(windows));
    }

    /// A child that ended but wasn't waited for keeps its entry on Unix. An app
    /// that the service started stays like that for a while after it was closed.
    #[cfg(unix)]
    #[test]
    fn an_ended_program_does_not_run() {
        let mut child = std::process::Command::new("/bin/sleep")
            .arg("600")
            .spawn()
            .unwrap();
        let runs = || {
            running_programs()
                .unwrap()
                .iter()
                .any(|program| program.pid == child.id())
        };
        assert!(runs());
        let status = std::process::Command::new("/bin/kill")
            .args(["-9", &child.id().to_string()])
            .status()
            .unwrap();
        assert!(status.success());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while runs() {
            assert!(std::time::Instant::now() < deadline, "still listed");
            std::thread::yield_now();
        }
        child.wait().unwrap();
    }

    /// Under load, a program that ends is seen in the middle of it. It must not
    /// pass for one that hides its path: Setup would ask the person to close it.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_program_that_is_ending_is_not_taken_for_a_hidden_one() {
        const NAME: &str = "subc-os-ending";
        let folder = cortexkit_test_support::ScratchDir::new("subc-os-ending");
        let program = folder.path().join(NAME);
        // Not a tool such as `true`: Ubuntu 26.04 has one program for all of them.
        std::fs::copy("/bin/sh", &program).unwrap();
        let done = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    while !done.load(std::sync::atomic::Ordering::Relaxed) {
                        // It runs for some milliseconds: on a busy computer, one that
                        // ends at once is always gone before its entry is read.
                        let ended = std::process::Command::new(&program)
                            .args(["-c", "i=0; while [ $i -lt 5000 ]; do i=$((i+1)); done"])
                            .status()
                            .unwrap();
                        assert!(ended.success());
                    }
                });
            }
            let mut seen = 0;
            let mut hidden = 0;
            let start = std::time::Instant::now();
            let ran = |seconds| start.elapsed() >= std::time::Duration::from_secs(seconds);
            while !ran(5) || (seen == 0 && !ran(60)) {
                for program in running_programs().unwrap() {
                    if program.is_named(NAME) {
                        seen += 1;
                        hidden += usize::from(program.path.is_none());
                    }
                }
            }
            done.store(true, std::sync::atomic::Ordering::Relaxed);
            assert!(seen > 0, "none of the programs was seen while it ran");
            assert_eq!(hidden, 0, "of {seen} seen");
        });
    }

    /// The app protects its memory, which hides its path from other programs of
    /// the same person. Its name stays readable.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_program_that_hides_its_path_keeps_its_names() {
        const CHILD: &str = "SUBC_OS_TEST_HIDDEN_PROGRAM";
        if std::env::var_os(CHILD).is_some() {
            rustix::process::set_dumpable_behavior(rustix::process::DumpableBehavior::NotDumpable)
                .unwrap();
            println!("hidden");
            std::thread::sleep(std::time::Duration::from_secs(600));
            return;
        }
        use std::io::BufRead as _;
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "running_programs::tests::a_program_that_hides_its_path_keeps_its_names",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut lines = std::io::BufReader::new(child.stdout.take().unwrap()).lines();
        while !lines.next().unwrap().unwrap().contains("hidden") {}
        let hidden = running_programs()
            .unwrap()
            .into_iter()
            .find(|program| program.pid == child.id());
        child.kill().unwrap();
        child.wait().unwrap();
        // A computer that mounts /proc with hidepid leaves it out completely.
        let mounts = std::fs::read_to_string("/proc/self/mountinfo").unwrap();
        if mounts.contains("hidepid=") {
            assert_eq!(hidden, None);
            return;
        }
        let hidden = hidden.expect("a hidden program is still listed");
        // Root may look into every process.
        if crate::effective_uid() != 0 {
            assert_eq!(hidden.path, None);
        }
        let name = std::env::current_exe().unwrap();
        let name = name.file_name().unwrap().to_str().unwrap();
        assert!(hidden.is_named(name), "{hidden:?}");
    }
}
