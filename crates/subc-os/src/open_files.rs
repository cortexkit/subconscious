//! The process-wide soft limit inherited by child processes and across exec.

use std::io;

use libc::{rlim_t, rlimit, RLIMIT_NOFILE};

const TARGET: rlim_t = 65_536;
const DARWIN_OPEN_MAX: rlim_t = 10_240;

/// Raise the open-file soft limit without changing the hard limit. Returns the
/// old and new soft limits. Call at startup, before spawning child processes.
pub fn raise_soft_limit() -> io::Result<(rlim_t, rlim_t)> {
    let limit = read_limit()?;
    raise(limit, set_limit, kernel_ceiling)
}

fn raise(
    mut limit: rlimit,
    mut set: impl FnMut(&rlimit) -> io::Result<()>,
    ceiling: impl FnOnce() -> Option<rlim_t>,
) -> io::Result<(rlim_t, rlim_t)> {
    let old = limit.rlim_cur;
    let first = TARGET.min(limit.rlim_max);
    if first <= old {
        return Ok((old, old));
    }
    limit.rlim_cur = first;
    let mut error = match set(&limit) {
        Ok(()) => return Ok((old, first)),
        Err(error) => error,
    };
    if cfg!(target_os = "macos") {
        // An unlimited hard limit doesn't override XNU's per-process ceiling;
        // some releases also refuse values above OPEN_MAX in that case.
        let next = ceiling().unwrap_or(first).min(first);
        for fallback in [next, DARWIN_OPEN_MAX.min(next)] {
            if fallback <= old || fallback >= limit.rlim_cur {
                continue;
            }
            limit.rlim_cur = fallback;
            match set(&limit) {
                Ok(()) => return Ok((old, fallback)),
                Err(refusal) => error = refusal,
            }
        }
    }
    Err(error)
}

#[allow(unsafe_code)]
fn read_limit() -> io::Result<rlimit> {
    let mut limit = rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: the kernel writes one rlimit into live, writable storage.
    if unsafe { libc::getrlimit(RLIMIT_NOFILE, &mut limit) } == 0 {
        Ok(limit)
    } else {
        Err(io::Error::last_os_error())
    }
}

#[allow(unsafe_code)]
fn set_limit(limit: &rlimit) -> io::Result<()> {
    // SAFETY: the kernel only reads the live rlimit passed by reference.
    if unsafe { libc::setrlimit(RLIMIT_NOFILE, limit) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
fn kernel_ceiling() -> Option<rlim_t> {
    let mut value: libc::c_int = 0;
    let mut size = std::mem::size_of_val(&value);
    // SAFETY: the name is nul-terminated, the value and size are writable, and
    // a null new-value pointer with length zero requests a read only.
    let status = unsafe {
        libc::sysctlbyname(
            c"kern.maxfilesperproc".as_ptr(),
            std::ptr::from_mut(&mut value).cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    (status == 0 && size == std::mem::size_of_val(&value) && value > 0).then_some(value as rlim_t)
}

#[cfg(target_os = "linux")]
fn kernel_ceiling() -> Option<rlim_t> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    #[test]
    fn open_files_raise_is_inherited_by_a_child() {
        // Isolate changes to the process-wide limit from other tests.
        const WORKER: &str = "SUBC_OPEN_FILES_TEST_WORKER";
        match std::env::var(WORKER).as_deref() {
            Ok("reader") => {
                assert_eq!(
                    read_limit().unwrap().rlim_cur.to_string(),
                    std::env::var("SUBC_OPEN_FILES_EXPECTED").unwrap()
                );
            }
            Ok("raiser") => {
                set_limit(&rlimit {
                    rlim_cur: 256,
                    rlim_max: 1_024,
                })
                .unwrap();
                assert_eq!(raise_soft_limit().unwrap(), (256, 1_024));
                assert_eq!(read_limit().unwrap().rlim_max, 1_024);
                let mut reader = worker_command();
                reader
                    .env(WORKER, "reader")
                    .env("SUBC_OPEN_FILES_EXPECTED", "1024");
                assert_worker(&mut reader);
            }
            _ => {
                let scratch = cortexkit_test_support::ScratchDir::new("open-file-limit");
                let mut raiser = worker_command();
                raiser.env(WORKER, "raiser");
                for name in ["XDG_DATA_HOME", "XDG_RUNTIME_DIR", "XDG_CONFIG_HOME"] {
                    raiser.env(name, scratch.path());
                }
                assert_worker(&mut raiser);
            }
        }
    }

    fn worker_command() -> Command {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command.args([
            "--exact",
            "open_files::tests::open_files_raise_is_inherited_by_a_child",
        ]);
        command
    }

    fn assert_worker(command: &mut Command) {
        let output = command.output().unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn open_files_never_lowers_an_already_higher_limit() {
        let old = TARGET + 1;
        assert_eq!(
            raise(
                rlimit {
                    rlim_cur: old,
                    rlim_max: old,
                },
                |_| panic!("a higher limit must be left alone"),
                || panic!("a higher limit needs no fallback"),
            )
            .unwrap(),
            (old, old)
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn open_files_macos_falls_back_to_kernel_ceiling_then_open_max() {
        let ceiling = 30_000;
        let mut attempts = Vec::new();
        let limits = raise(
            rlimit {
                rlim_cur: 256,
                rlim_max: libc::RLIM_INFINITY,
            },
            |limit| {
                assert_eq!(limit.rlim_max, libc::RLIM_INFINITY);
                attempts.push(limit.rlim_cur);
                if limit.rlim_cur > DARWIN_OPEN_MAX {
                    Err(io::Error::from_raw_os_error(libc::EINVAL))
                } else {
                    Ok(())
                }
            },
            || Some(ceiling),
        )
        .unwrap();
        assert_eq!(attempts, [TARGET, ceiling, DARWIN_OPEN_MAX]);
        assert_eq!(limits, (256, DARWIN_OPEN_MAX));
    }
}
