//! Caller descriptions from daemon-owned connection endpoints, never client
//! claims. A missing OS lookup is an ordinary unidentified caller, not a refusal.

use crate::program_place::{data_folder, known_path};
use std::net::SocketAddr;
use std::path::Path;
use subc_os::local_peer::DiagnosticProcess;
use subc_os::socket_peer::{loopback_socket_peer, SocketPeer};
use tokio::net::TcpStream;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CallerIdentity {
    resolved: Option<SocketPeer>,
    daemon_settings: bool,
    a_modules: bool,
    alfonso: bool,
}

impl CallerIdentity {
    /// Resolve the connecting process from an accepted stream. This best-effort
    /// OS lookup is blocking and supplies descriptive information only.
    pub fn lookup(accepted: &TcpStream) -> Self {
        Self::lookup_with(accepted, loopback_socket_peer)
    }

    /// Resolve an endpoint pair captured from the daemon's accepted socket.
    /// Like `lookup`, this walks OS process tables and must run off async workers.
    pub(crate) fn lookup_endpoints(local: SocketAddr, peer: SocketAddr) -> Self {
        Self::from_lookup_result(loopback_socket_peer(local, peer))
    }

    /// Resolve the process that opened a connection to the local endpoint, as
    /// the system named it when the daemon accepted the connection.
    pub(crate) fn lookup_opener(opener: &DiagnosticProcess) -> Self {
        Self::from_lookup_result(opener.executable().map(|executable| SocketPeer {
            pid: opener.pid(),
            executable,
        }))
    }

    fn lookup_with(
        accepted: &TcpStream,
        lookup: impl FnOnce(SocketAddr, SocketAddr) -> Option<SocketPeer>,
    ) -> Self {
        Self::from_lookup_result(
            accepted
                .local_addr()
                .ok()
                .zip(accepted.peer_addr().ok())
                .and_then(|(local, peer)| lookup(local, peer)),
        )
    }

    /// The program keeps the path that people know it by, also when it lies
    /// inside an app. So a question names it in the same words as before, and
    /// an update that brings the app doesn't end a pause after three refusals.
    pub(crate) fn from_lookup_result(resolved: Option<SocketPeer>) -> Self {
        Self {
            resolved: resolved.map(|caller| SocketPeer {
                executable: known_path(data_folder().as_deref(), caller.executable),
                ..caller
            }),
            daemon_settings: false,
            a_modules: false,
            alfonso: false,
        }
    }

    pub(crate) fn daemon_settings() -> Self {
        Self {
            resolved: None,
            daemon_settings: true,
            a_modules: false,
            alfonso: false,
        }
    }

    pub(crate) fn is_daemon_settings(&self) -> bool {
        self.daemon_settings
    }

    /// Mark a process of a module, for example one that an agent started. No
    /// setting lets its changes apply without a person.
    pub(crate) fn placed(self, a_modules: bool) -> Self {
        Self { a_modules, ..self }
    }

    pub(crate) fn is_a_modules(&self) -> bool {
        self.a_modules
    }

    /// The connection of an Alfonso that the service recognises. Alfonso hides its
    /// process from other programs of the account, so the system often can't name it.
    pub(crate) fn recognised_alfonso(self) -> Self {
        Self {
            alfonso: true,
            ..self
        }
    }

    pub(crate) fn is_alfonso(&self) -> bool {
        self.alfonso
    }

    pub fn pid(&self) -> Option<u32> {
        self.resolved.as_ref().map(|caller| caller.pid)
    }

    /// The executable key for caller cooldowns, or `None` when the connection
    /// must be used as the fallback key instead.
    pub fn executable(&self) -> Option<&Path> {
        self.resolved
            .as_ref()
            .map(|caller| caller.executable.as_path())
    }

    /// An unbounded description. Prompt builders must still sanitize and limit
    /// the executable path to their own text budget.
    pub fn description(&self) -> String {
        if self.daemon_settings {
            return "A settings file changed".into();
        }
        match &self.resolved {
            Some(caller) => format!("pid {} ({})", caller.pid, caller.executable.display()),
            None => "an unidentified local process".to_owned(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[tokio::test]
    async fn forced_lookup_failure_is_an_ordinary_unidentified_caller() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let (accepted, _) = listener.accept().await.unwrap();
        let caller = CallerIdentity::lookup_with(&accepted, |local, peer| {
            assert_eq!(local, listener.local_addr().unwrap());
            assert_eq!(peer, client.local_addr().unwrap());
            None
        });
        assert_eq!(caller.description(), "an unidentified local process");
        assert_eq!(caller.pid(), None);
        assert_eq!(caller.executable(), None);
        assert_eq!(caller, CallerIdentity::default());
    }

    #[test]
    fn a_local_caller_is_named_while_it_runs() {
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                "caller_identity::tests::waits_for_input",
            ])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let opener = DiagnosticProcess::capture(child.id());
        let caller = CallerIdentity::lookup_opener(&opener);
        drop(child.stdin.take());
        child.wait().unwrap();

        assert_eq!(caller.pid(), Some(child.id()));
        assert_eq!(
            caller
                .executable()
                .and_then(|path| path.canonicalize().ok()),
            std::env::current_exe().unwrap().canonicalize().ok()
        );
        assert_eq!(
            CallerIdentity::lookup_opener(&opener),
            CallerIdentity::default()
        );
    }

    /// The system names the file inside the app. People and earlier refusals
    /// know the program by its path in `bin/`.
    #[cfg(unix)]
    #[test]
    fn a_caller_in_an_app_is_named_by_its_path_in_bin() {
        let scratch = cortexkit_test_support::ScratchDir::new("caller-in-app");
        let data = scratch.canonicalize().unwrap();
        std::fs::create_dir(data.join("bin")).unwrap();
        let program = data.join("bin/ck-widget");
        crate::program_place::tests::copy(&std::env::current_exe().unwrap(), &program);
        let in_app =
            crate::program_place::tests::put_into_app(&data, "widget", "Widget", "ck-widget");
        let mut child = std::process::Command::new(&program)
            .args([
                "--ignored",
                "--exact",
                "caller_identity::tests::waits_for_input",
            ])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        // For a moment, the system can still name the program that started it.
        let own = std::env::current_exe().unwrap().canonicalize().unwrap();
        let end = std::time::Instant::now() + std::time::Duration::from_secs(30);
        let seen = loop {
            let seen = DiagnosticProcess::capture(child.id()).executable();
            let started = seen.as_ref().and_then(|path| path.canonicalize().ok());
            if started.is_some_and(|path| path != own) || std::time::Instant::now() > end {
                break seen;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        };
        drop(child.stdin.take());
        child.wait().unwrap();

        let seen = seen.unwrap().canonicalize().unwrap();
        assert_eq!(seen, in_app);
        assert_eq!(known_path(Some(&data), seen), program);
    }

    #[test]
    #[ignore = "the program that a_local_caller_is_named_while_it_runs starts"]
    fn waits_for_input() {
        let _ = std::io::stdin().read_line(&mut String::new());
    }

    #[test]
    fn resolved_description_keeps_pid_and_executable() {
        let caller = CallerIdentity::from_lookup_result(Some(SocketPeer {
            pid: 4121,
            executable: PathBuf::from("/bin/helper"),
        }));
        assert_eq!(caller.pid(), Some(4121));
        assert_eq!(caller.executable(), Some(Path::new("/bin/helper")));
        assert_eq!(caller.description(), "pid 4121 (/bin/helper)");
    }
}
