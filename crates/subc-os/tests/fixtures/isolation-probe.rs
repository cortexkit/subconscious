//! Child for the isolated-spawn tests; never used as a real module.
//!
//! Before opening anything itself, it scans every descriptor number with
//! `F_GETFD`, so the list holds only what it inherited. Then it reads its
//! standard input to the end and reports, one `key=value` per line on its
//! standard output: the open descriptors, the number of environment
//! variables, the working directory, whether descriptors 0 and 1 are pipes and
//! 2 is `/dev/null`, its blocked-signal mask, whether SIGPIPE and SIGINT are
//! at their default action, and the input it read. It also writes a marker to its
//! standard error, which the tests expect to reach nobody.

// A Rust `main` runs the standard library's startup code first, which sets
// SIGPIPE to ignored and would hide the disposition this probe inherited. A C
// `main` skips that startup code, so the probe reports what it was given.
#![cfg_attr(target_os = "macos", no_main)]

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
#[no_mangle]
pub extern "C" fn main(_argc: libc::c_int, _argv: *const *const libc::c_char) -> libc::c_int {
    use std::io::{Read, Write};

    // SAFETY: each call reads only kernel state or writes into a live local.
    let (open, pipes, null, mask, sigpipe, sigint) = unsafe {
        // The soft descriptor limit bounds every number this process could hold.
        let limit = libc::getdtablesize().clamp(3, 1 << 16);
        let open: Vec<String> = (0..limit)
            .filter(|&fd| libc::fcntl(fd, libc::F_GETFD) != -1)
            .map(|fd| fd.to_string())
            .collect();
        let mode = |fd| {
            let mut facts: libc::stat = std::mem::zeroed();
            (libc::fstat(fd, &mut facts) == 0).then_some(facts)
        };
        let is_pipe = |fd| mode(fd).is_some_and(|f| f.st_mode & libc::S_IFMT == libc::S_IFIFO);
        let mut dev_null: libc::stat = std::mem::zeroed();
        assert_eq!(libc::stat(c"/dev/null".as_ptr(), &mut dev_null), 0);
        let null = mode(2).is_some_and(|f| {
            f.st_mode & libc::S_IFMT == libc::S_IFCHR && f.st_rdev == dev_null.st_rdev
        });
        // A null new set only reads the current mask.
        let mut mask: libc::sigset_t = std::mem::zeroed();
        assert_eq!(
            libc::sigprocmask(libc::SIG_BLOCK, std::ptr::null(), &mut mask),
            0
        );
        let disposition = |signal| {
            let mut action: libc::sigaction = std::mem::zeroed();
            assert_eq!(libc::sigaction(signal, std::ptr::null(), &mut action), 0);
            match action.sa_sigaction {
                libc::SIG_DFL => "default",
                libc::SIG_IGN => "ignored",
                _ => "handled",
            }
        };
        (
            open.join(","),
            is_pipe(0) && is_pipe(1),
            null,
            mask,
            disposition(libc::SIGPIPE),
            disposition(libc::SIGINT),
        )
    };
    let mut input = String::new();
    std::io::stdin().read_to_string(&mut input).unwrap();
    let _ = std::io::stderr().write_all(b"isolation-probe-stderr-marker\n");
    let cwd = std::env::current_dir().unwrap();
    print!(
        "fds={open}\nenv={}\ncwd={}\npipes={pipes}\nstderr_null={null}\nmask={mask:#x}\n\
         sigpipe={sigpipe}\nsigint={sigint}\ninput={input}\n",
        std::env::vars_os().count(),
        cwd.display(),
    );
    std::io::stdout().flush().unwrap();
    0
}

#[cfg(not(target_os = "macos"))]
fn main() {}
