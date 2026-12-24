//! The environment an app gets on Linux, and whose screen that leads to.
//!
//! A program finds its screen through environment variables, and the service
//! can't rely on its own. It starts with the person's service manager, often
//! before their desktop runs. The desktop then puts its variables into the
//! manager's environment, but systemd never changes the environment of a
//! service that already runs. After a logout the variables stay there, although
//! their screen is gone. So each start of an app asks the manager again, and
//! looks who runs the display server that the variables lead to.

use std::{
    collections::BTreeMap,
    ffi::{OsStr, OsString},
    io,
    os::{
        fd::AsFd,
        linux::net::SocketAddrExt,
        unix::{
            ffi::OsStrExt,
            net::{SocketAddr, UnixStream},
        },
    },
    path::{Path, PathBuf},
};

use subc_os::{child_spawn, login_session, user_scope};

pub(super) type Environment = BTreeMap<OsString, OsString>;

/// The service manager's environment is a few kilobytes. More is a fault.
const MAX_ENVIRONMENT_BYTES: u64 = 1024 * 1024;

/// Whose screen counts, and where to look for it.
struct Person {
    uid: u32,
    x11_sockets: PathBuf,
    has_x11_display: fn(u32, u32) -> bool,
}

/// `own`, with the screen, the desktop and the language of the person's present
/// session. `None` when this account has no screen open. This waits for local
/// answers, so call it where waiting is allowed.
pub(super) fn with_screen(own: Environment) -> Option<Environment> {
    let person = Person {
        uid: subc_os::effective_uid(),
        x11_sockets: "/tmp/.X11-unix".into(),
        has_x11_display: login_session::has_x11_display,
    };
    let manager = manager_environment()
        .inspect_err(|error| tracing::debug!(%error, "no environment of a service manager"))
        .unwrap_or_default();
    person.choose(manager, own)
}

/// What the person's service manager would give a service that starts now.
fn manager_environment() -> io::Result<Environment> {
    use std::io::Read;
    #[derive(serde::Deserialize)]
    struct Property {
        data: Vec<String>,
    }
    let mut command = user_scope::manager_environment_command()
        .ok_or_else(|| io::Error::other("this session has no bus"))?;
    let mut child = child_spawn::spawn(&mut command)?;
    let mut answer = Vec::new();
    let output = child.stdout.take().expect("busctl's output is piped");
    let read = output.take(MAX_ENVIRONMENT_BYTES).read_to_end(&mut answer);
    // Ends a program that still writes. One that is through is only reaped.
    let _ = child.kill();
    child.wait()?;
    read?;
    let property: Property = serde_json::from_slice(&answer)?;
    let variables = property.data.iter().filter_map(|line| line.split_once('='));
    Ok(variables
        .map(|(name, value)| (name.into(), value.into()))
        .collect())
}

/// The variables that describe one session. They come from the same environment
/// as the screen, never mixed: an `XAUTHORITY` of one session doesn't open the
/// `DISPLAY` of another.
fn describes_the_session(name: &OsStr) -> bool {
    matches!(
        name.as_bytes(),
        b"DISPLAY"
            | b"XAUTHORITY"
            | b"WAYLAND_DISPLAY"
            | b"XDG_CURRENT_DESKTOP"
            | b"XDG_SESSION_TYPE"
            | b"XMODIFIERS"
    )
}

fn is_language(name: &OsStr) -> bool {
    name == "LANG" || name.as_bytes().starts_with(b"LC_")
}

impl Person {
    fn choose(&self, manager: Environment, own: Environment) -> Option<Environment> {
        let runtime = own.get(OsStr::new("XDG_RUNTIME_DIR")).cloned();
        let session = [&manager, &own]
            .into_iter()
            .find_map(|environment| self.session(environment, runtime.as_deref()))?;
        let speaks = session.keys().any(|name| is_language(name));
        let mut result = own;
        result.retain(|name, _| !(describes_the_session(name) || speaks && is_language(name)));
        result.extend(session);
        Some(result)
    }

    /// What `environment` says about its session, if that session shows a screen
    /// of this person. A display that isn't theirs is left out. `runtime` is the
    /// runtime folder that the app gets.
    fn session(&self, environment: &Environment, runtime: Option<&OsStr>) -> Option<Environment> {
        let value = |name: &str| {
            environment
                .get(OsStr::new(name))
                .filter(|value| !value.is_empty())
        };
        let wayland = value("WAYLAND_DISPLAY").is_some_and(|name| {
            // An absolute name replaces the folder, as in the Wayland library.
            let socket = Path::new(runtime.unwrap_or_default()).join(name);
            socket.is_absolute() && self.runs_wayland(&socket)
        });
        let x11 = value("DISPLAY")
            .and_then(|display| x11_number(display.to_str()?))
            .is_some_and(|number| self.runs_x11(number));
        if !wayland && !x11 {
            return None;
        }
        let session = environment.iter().filter(|(name, _)| {
            is_language(name)
                || describes_the_session(name)
                    && match name.as_bytes() {
                        b"WAYLAND_DISPLAY" => wayland,
                        b"DISPLAY" | b"XAUTHORITY" => x11,
                        _ => true,
                    }
        });
        Some(
            session
                .map(|(name, value)| (name.clone(), value.clone()))
                .collect(),
        )
    }

    fn runs_wayland(&self, socket: &Path) -> bool {
        // A Wayland server always runs under the account whose session it shows.
        SocketAddr::from_pathname(socket)
            .and_then(|address| server_of(&address))
            .is_ok_and(|server| server.uid == self.uid)
    }

    /// Any account may listen under the name of a display that isn't in use, and
    /// some computers preset `DISPLAY=:0` for everybody. The app would then show
    /// itself, and take its input, on a stranger's screen.
    fn runs_x11(&self, number: u32) -> bool {
        let path = self.x11_sockets.join(format!("X{number}"));
        // The X library asks the abstract name first, and goes to the file only
        // when nobody listens there. The answer must be about the same server.
        let server = SocketAddr::from_abstract_name(path.as_os_str().as_bytes())
            .and_then(|address| server_of(&address))
            .or_else(|_| server_of(&SocketAddr::from_pathname(&path)?));
        server.is_ok_and(|server| self.owns(&server, number))
    }

    fn owns(&self, server: &Server, number: u32) -> bool {
        server.uid == self.uid
            // Some computers run X11 as root for whoever signs in.
            || server.uid == 0
                && ((self.has_x11_display)(self.uid, number)
                    || server.runs_in_a_session_of(self.uid))
    }
}

/// The number of a display on this computer, such as 1 for `:1.0`. A display of
/// another computer has a host name in front.
fn x11_number(display: &str) -> Option<u32> {
    let (number, screen) = match display.strip_prefix(':')?.split_once('.') {
        Some((number, screen)) => (number, screen),
        None => (display.strip_prefix(':')?, "0"),
    };
    screen.parse::<u32>().ok()?;
    number.parse().ok()
}

struct Server {
    uid: u32,
    pid: u32,
}

fn server_of(address: &SocketAddr) -> io::Result<Server> {
    let stream = UnixStream::connect_addr(address)?;
    let (uid, pid) =
        subc_os::local_peer::socket_peer(stream.as_fd()).ok_or_else(io::Error::last_os_error)?;
    Ok(Server { uid, pid })
}

impl Server {
    /// systemd puts every program of a login into the account's own slice.
    /// Nobody but root can put a process of root there.
    fn runs_in_a_session_of(&self, uid: u32) -> bool {
        let slice = format!("user-{uid}.slice");
        std::fs::read_to_string(format!("/proc/{}/cgroup", self.pid))
            .is_ok_and(|groups| groups.split(['/', '\n']).any(|part| part == slice))
    }
}

#[cfg(test)]
mod tests;
