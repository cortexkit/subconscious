#![allow(unsafe_code)]

use super::{CapturedPeer, Confinement};
use std::{
    io::{self, Read},
    os::unix::net::{UnixListener, UnixStream},
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};

#[test]
#[ignore = "started by the confinement tests"]
fn confinement_child() {
    let mut socket =
        UnixStream::connect(std::env::var_os("SUBC_CONFINEMENT_SOCKET").unwrap()).unwrap();
    assert_eq!(socket.read(&mut [0]).unwrap(), 0);
}

struct Fixture {
    listener: UnixListener,
    path: PathBuf,
    child: Option<Child>,
}

impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "subc-conf-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let listener = UnixListener::bind(&path).unwrap();
        listener.set_nonblocking(true).unwrap();
        Self {
            listener,
            path,
            child: None,
        }
    }

    fn start(&mut self, wrapper: &[&str], nnp: bool) -> io::Result<()> {
        let exe = std::env::current_exe().unwrap();
        let mut command = if let Some((program, flags)) = wrapper.split_first() {
            let mut command = Command::new(program);
            command.args(flags).arg(exe);
            command
        } else {
            Command::new(exe)
        };
        command
            .args([
                "--exact",
                "local_peer::confinement::tests::confinement_child",
                "--ignored",
            ])
            .env("SUBC_CONFINEMENT_SOCKET", &self.path)
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        #[cfg(target_os = "linux")]
        if nnp {
            use std::os::unix::process::CommandExt;
            // The flag belongs to a thread. A sandbox sets it before it starts the
            // program, so every thread has it; the test harness runs a test beside
            // its main thread, where setting it would stay unseen.
            // SAFETY: prctl is async-signal-safe and acts only on the forked child.
            unsafe {
                command.pre_exec(|| {
                    if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) == 0 {
                        Ok(())
                    } else {
                        Err(io::Error::last_os_error())
                    }
                });
            }
        }
        #[cfg(not(target_os = "linux"))]
        assert!(!nnp, "only Linux has the flag");
        self.child = Some(command.spawn()?);
        Ok(())
    }

    fn accept(&mut self) -> Result<(CapturedPeer, UnixStream), String> {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match self.listener.accept() {
                Ok((socket, _)) => {
                    let peer = crate::local_peer::capture_unix_peer_credentials(&socket);
                    return Ok((peer, socket));
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                Err(error) => panic!("accept: {error}"),
            }
            if self.child.as_mut().unwrap().try_wait().unwrap().is_some() {
                let output = self.child.take().unwrap().wait_with_output().unwrap();
                return Err(String::from_utf8_lossy(&output.stderr).into_owned());
            }
            assert!(Instant::now() < deadline, "fixture did not connect");
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        let _ = std::fs::remove_file(&self.path);
    }
}

/// `expected`, or `Unknown` where this test process has `NoNewPrivs` itself.
#[cfg(target_os = "linux")]
fn without_the_flag(expected: Confinement) -> Confinement {
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    let set = status
        .lines()
        .filter_map(|line| line.strip_prefix("NoNewPrivs:"))
        .any(|value| value.trim() == "1");
    if set {
        Confinement::Unknown
    } else {
        expected
    }
}

#[test]
fn confinement_unconfined_child_and_ended_process() {
    let mut fixture = Fixture::new();
    fixture.start(&[], false).unwrap();
    let (peer, socket) = fixture.accept().unwrap();
    // Where the test runner sets the flag on everything, it says nothing.
    #[cfg(target_os = "linux")]
    let expected = without_the_flag(Confinement::No);
    #[cfg(target_os = "macos")]
    let expected = Confinement::No;
    assert_eq!(peer.confined(), expected);
    drop(socket);
    assert!(fixture.child.as_mut().unwrap().wait().unwrap().success());
    assert_eq!(peer.confined(), Confinement::Unknown);
}

#[cfg(target_os = "macos")]
#[test]
fn confinement_seatbelt_profile_on_child() {
    let mut fixture = Fixture::new();
    fixture
        .start(
            &["/usr/bin/sandbox-exec", "-p", "(version 1)(allow default)"],
            false,
        )
        .unwrap();
    let (peer, _socket) = fixture.accept().unwrap();
    assert_eq!(peer.confined(), Confinement::Yes);
}

#[cfg(target_os = "linux")]
#[test]
fn confinement_no_new_privs_on_child() {
    let mut fixture = Fixture::new();
    fixture.start(&[], true).unwrap();
    let (peer, _socket) = fixture.accept().unwrap();
    assert_eq!(peer.confined(), without_the_flag(Confinement::Yes));
}

#[cfg(target_os = "linux")]
#[test]
fn confinement_user_and_mount_namespaces_on_child() {
    let mut fixture = Fixture::new();
    match fixture.start(
        &["unshare", "--user", "--mount", "--map-current-user", "--"],
        false,
    ) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            eprintln!("skipped: unshare is not installed");
            return;
        }
        result => result.unwrap(),
    }
    match fixture.accept() {
        Ok((peer, _socket)) => assert_eq!(peer.confined(), Confinement::Yes),
        Err(stderr)
            if stderr.contains("Operation not permitted")
                || stderr.contains("Permission denied") =>
        {
            eprintln!(
                "skipped: cannot create user and mount namespaces: {}",
                stderr.trim()
            );
        }
        Err(stderr) => panic!("unshare child did not connect: {stderr}"),
    }
}
