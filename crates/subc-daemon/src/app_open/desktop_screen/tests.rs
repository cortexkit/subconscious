use super::*;
use cortexkit_test_support::ScratchDir;
use std::os::unix::net::UnixListener;

fn environment(variables: &[(&str, &str)]) -> Environment {
    variables
        .iter()
        .map(|(name, value)| ((*name).into(), (*value).into()))
        .collect()
}

fn person(sockets: &Path) -> Person {
    Person {
        uid: subc_os::effective_uid(),
        x11_sockets: sockets.into(),
        has_x11_display: |_, _| false,
    }
}

/// A display server of this account, as a file.
fn serve(path: PathBuf) -> UnixListener {
    UnixListener::bind(path).unwrap()
}

#[test]
fn the_managers_session_replaces_the_services_old_one_as_a_whole() {
    let sockets = ScratchDir::new("app-screen");
    let _server = serve(sockets.join("X4"));
    let _old = serve(sockets.join("X3"));
    let own = environment(&[
        ("DISPLAY", ":3"),
        ("XAUTHORITY", "/run/old"),
        ("XDG_SESSION_TYPE", "tty"),
        ("LANG", "C.UTF-8"),
        ("LC_TIME", "C"),
        ("PATH", "/usr/bin"),
        ("HOME", "/home/ada"),
    ]);
    let manager = environment(&[
        ("DISPLAY", ":4"),
        ("XDG_CURRENT_DESKTOP", "KDE"),
        ("LANG", "tr_TR.UTF-8"),
        ("PATH", "/opt/other"),
        ("HOME", "/elsewhere"),
        ("LD_PRELOAD", "/tmp/evil.so"),
    ]);
    assert_eq!(
        person(&sockets).choose(manager, own.clone()).unwrap(),
        environment(&[
            ("DISPLAY", ":4"),
            ("XDG_CURRENT_DESKTOP", "KDE"),
            ("LANG", "tr_TR.UTF-8"),
            ("PATH", "/usr/bin"),
            ("HOME", "/home/ada"),
        ])
    );
    // A computer without a service manager keeps what the service has.
    assert_eq!(
        person(&sockets).choose(Environment::new(), own.clone()),
        Some(own)
    );
}

#[test]
fn only_a_display_that_answers_is_passed_on() {
    let sockets = ScratchDir::new("app-screen");
    let _wayland = serve(sockets.join("wayland-0"));
    let _x11 = serve(sockets.join("X4"));
    let runtime = sockets.to_str().unwrap();
    let absolute = sockets.join("wayland-0");
    let screen = |display: &str, wayland: &str| {
        let own = environment(&[("XDG_RUNTIME_DIR", runtime)]);
        let manager = environment(&[
            ("DISPLAY", display),
            ("XAUTHORITY", "/run/cookie"),
            ("WAYLAND_DISPLAY", wayland),
        ]);
        let found = person(&sockets).choose(manager, own)?;
        let names = found.into_keys().map(|name| name.into_string().unwrap());
        Some(names.collect::<Vec<_>>())
    };
    let runtime = "XDG_RUNTIME_DIR";
    let both = ["DISPLAY", "WAYLAND_DISPLAY", "XAUTHORITY", runtime];
    let wayland = ["WAYLAND_DISPLAY", runtime];
    let x11 = ["DISPLAY", "XAUTHORITY", runtime];
    assert_eq!(screen(":4.0", "wayland-0").unwrap(), both);
    assert_eq!(
        screen(":9", absolute.to_str().unwrap()).unwrap(),
        wayland,
        "a dead X11 display must not reach a program that prefers X11"
    );
    assert_eq!(screen(":4", "wayland-7").unwrap(), x11);
    for (display, wayland) in [
        (":9", "wayland-7"),
        ("", ""),
        ("localhost:4.0", ""),
        ("other:4", ""),
        (":4.x", ""),
        (":", ""),
        ("nonsense", ""),
    ] {
        assert_eq!(screen(display, wayland), None, "{display} {wayland}");
    }
    // The app looks for the socket in its own runtime folder.
    let manager = environment(&[
        ("XDG_RUNTIME_DIR", sockets.to_str().unwrap()),
        ("WAYLAND_DISPLAY", "wayland-0"),
    ]);
    for own in [environment(&[(runtime, "/nowhere")]), Environment::new()] {
        assert_eq!(person(&sockets).choose(manager.clone(), own), None);
    }
}

/// The X library asks the abstract name before the file, so the answer must come
/// from there, too.
#[test]
fn the_abstract_name_of_a_display_counts_first() {
    let sockets = ScratchDir::new("app-screen");
    let _file = serve(sockets.join("X4"));
    let name = sockets.join("X4");
    let address = SocketAddr::from_abstract_name(name.as_os_str().as_bytes()).unwrap();
    let abstract_name = UnixListener::bind_addr(&address).unwrap();
    abstract_name.set_nonblocking(true).unwrap();
    assert!(person(&sockets).runs_x11(4));
    assert!(abstract_name.accept().is_ok());
}

#[test]
fn a_display_server_of_another_account_doesnt_count() {
    let sockets = ScratchDir::new("app-screen");
    let _x11 = serve(sockets.join("X4"));
    let _wayland = serve(sockets.join("wayland-0"));
    let somebody_else = Person {
        uid: subc_os::effective_uid() + 1,
        ..person(&sockets)
    };
    assert!(!somebody_else.runs_x11(4));
    assert!(!somebody_else.runs_wayland(&sockets.join("wayland-0")));
}

/// Root runs the X11 server on some computers, for whoever signed in there. It
/// may be another person's screen.
#[test]
fn a_display_server_of_root_counts_only_for_a_session_of_this_account() {
    // An account that runs nothing here, so no program is in its slice.
    let uid = 4_000_000_000;
    let owns = |has_x11_display, server_uid| {
        let person = Person {
            uid,
            x11_sockets: PathBuf::new(),
            has_x11_display,
        };
        let pid = std::process::id();
        person.owns(
            &Server {
                uid: server_uid,
                pid,
            },
            4,
        )
    };
    assert!(!owns(|_, _| false, 0));
    assert!(owns(|uid, number| (uid, number) == (4_000_000_000, 4), 0));
    // A stranger's server doesn't count, whatever the session says.
    assert!(!owns(|_, _| true, 1234));
    assert!(owns(|_, _| false, uid));
}
