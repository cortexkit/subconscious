#![deny(unsafe_code)]
#![cfg_attr(windows, windows_subsystem = "windows")]

use std::{ffi::OsString, path::PathBuf, process};

use cortexkit_cli_output::{errln, outln, write_all};
use cortexkit_log::{Config, SegmentRetention};

fn main() {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    if args == ["--causes"] {
        print_required(subc_daemon::CAUSES_JSON);
        return;
    }
    // Upgrade executes exactly this standalone probe, even when the active
    // daemon itself was started with resume flags. No startup code runs for it.
    if args == ["--build-info"] {
        #[cfg(all(
            feature = "test-support",
            any(target_os = "linux", target_os = "macos")
        ))]
        if env!("CARGO_BIN_NAME") == "ck-subc-under-test" && upgrade_target_fixture::run(&args) {
            return;
        }
        print_build_info();
        return;
    }
    // Module arguments (including --version) are settled before any runtime,
    // logger, config, or daemon probe can interpret them.
    #[cfg(feature = "test-support")]
    if env!("CARGO_BIN_NAME") == "ck-subc-under-test" {
        #[cfg(target_os = "macos")]
        privacy_exec_barrier::hold(&args);
        subc_os::privacy_identity::trampoline_main_for_test(&args);
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if upgrade_target_fixture::run(&args) {
            return;
        }
    }
    subc_os::privacy_identity::trampoline_main(&args);
    let resume_requested = args
        .iter()
        .any(|arg| arg == "--resume-handover" || arg == "--handover-key-fd");
    if !resume_requested && args.iter().any(|arg| arg == "--build-info") {
        // Upgrade compares this offline identity with the running daemon's
        // server.describe response before claiming the new release is live.
        print_build_info();
        return;
    }
    startup(&args, resume_requested);
}

#[cfg(all(target_os = "macos", feature = "test-support"))]
#[path = "../tests/fixtures/privacy-exec-barrier.rs"]
mod privacy_exec_barrier;

fn print_build_info() {
    print_required(&format!("{}\n", build_info()));
}

/// For a document that another program waits for.
fn print_required(text: &str) {
    if let Err(error) = write_all(text.as_bytes()) {
        errln!("ck-subc: the output could not be written: {error}");
        process::exit(1);
    }
}

/// The version of this program. A test program can stand in for another one.
fn core_version() -> String {
    #[cfg(all(
        feature = "test-support",
        any(target_os = "linux", target_os = "macos")
    ))]
    if env!("CARGO_BIN_NAME") == "ck-subc-under-test" {
        let trailer = upgrade_target_fixture::trailer();
        if let Some(version) = trailer
            .as_ref()
            .and_then(|it| it.get("core_version")?.as_str())
        {
            return version.to_owned();
        }
    }
    env!("CARGO_PKG_VERSION").to_owned()
}

fn build_info() -> serde_json::Value {
    let alfonso = subc_daemon::operator_apps::release_recognition();
    #[cfg_attr(
        not(all(
            feature = "test-support",
            any(target_os = "linux", target_os = "macos")
        )),
        allow(unused_mut)
    )]
    let mut info = serde_json::json!({
        "core_version": core_version(),
        "daemon_version": subc_daemon::VERSION,
        "build_git_sha": embedded_build_identity(option_env!("SUBC_BUILD_GIT_SHA"), 40),
        "build_lock_digest": embedded_build_identity(option_env!("SUBC_BUILD_LOCK_DIGEST"), 64),
        "handover_versions": subc_daemon::bootstrap::HANDOVER_VERSIONS,
        // Which released Alfonso this build recognises. The release workflow
        // reads it from every program that it is about to publish.
        "recognised_alfonso": {
            "oldest_version": alfonso.oldest_version.map(|version| version.to_string()),
            "macos": alfonso.macos,
            "windows": alfonso.windows,
            "linux": alfonso.linux,
        },
    });
    #[cfg(all(
        feature = "test-support",
        any(target_os = "linux", target_os = "macos")
    ))]
    if env!("CARGO_BIN_NAME") == "ck-subc-under-test" {
        for (name, value) in upgrade_target_fixture::trailer().into_iter().flatten() {
            info[name] = value;
        }
    }
    info
}

#[cfg(test)]
#[test]
fn offline_build_info_reports_daemon_library_version() {
    assert_eq!(build_info()["daemon_version"], subc_daemon::VERSION);
    assert!(semver::Version::parse(subc_daemon::VERSION).is_ok());
}

#[cfg(test)]
#[test]
fn offline_build_info_names_the_released_alfonso_it_recognises() {
    assert_eq!(
        build_info()["recognised_alfonso"],
        serde_json::json!({
            "oldest_version": "0.2.1", "macos": true, "windows": true, "linux": true,
        })
    );
}

#[cfg(all(
    feature = "test-support",
    any(target_os = "linux", target_os = "macos")
))]
#[path = "upgrade_target_fixture.rs"]
mod upgrade_target_fixture;

fn embedded_build_identity(value: Option<&str>, length: usize) -> Option<&str> {
    value
        .filter(|value| value.len() == length && value.bytes().all(|byte| byte.is_ascii_hexdigit()))
}

fn startup(args: &[OsString], resume_requested: bool) {
    subc_os::protect_current_thread().expect("protect daemon startup thread");
    #[cfg(target_os = "macos")]
    subc_os::settle_before_forks();

    // Handle --version and --help before tracing, bootstrap, or any runtime
    // state, so neither touches the start-lock nor reports an already-running daemon.
    //
    // HELP MUST BE HANDLED HERE FOR THE SAME REASON --version IS. Without it, a help
    // request falls through into bootstrap and RUNS THE DAEMON STARTUP PATH: today
    // it stops at the singleton lock and logs "subc daemon already running", which
    // looks harmless and is safe only by CIRCUMSTANCE -- the circumstance being that
    // a daemon happens to be up. On a machine where none is, the same invocation
    // claims the start-lock, publishes a connection file and binds the port. An
    // operator asking a daemon binary what its flags are would start it.
    //
    // Scanned across all arguments rather than only the first, because the shape
    // someone types is a real invocation with the flag appended.
    if !resume_requested && args.iter().any(|arg| arg == "--version") {
        outln!("ck-subc {}", core_version());
        return;
    }
    // PARSE-THEN-ACT: EVERY argument is settled before writing daemon state, not
    // just the two recognised ones. Handling --help and --version early while
    // letting anything else fall through leaves the original defect for every OTHER
    // argument -- a typo, a flag copied from another tool, a stale invocation -- all
    // of which would silently START A DAEMON.
    let DaemonArgs {
        config_store_root,
        resume,
    } = match parse_daemon_args(args) {
        Ok(parsed) => parsed,
        Err(error) => {
            eprintln!("ck-subc: {error}\nRun ck-subc --help for accepted arguments.");
            process::exit(2);
        }
    };
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    if resume.is_some() {
        eprintln!("ck-subc: in-place daemon resume is not supported on this platform");
        process::exit(2);
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let resume = resume.map(|(path, key_fd)| {
        // SAFETY: This is synchronous process entry with both resume arguments
        // checked. Neither a probe flag nor the privacy-identity trampoline
        // (`subc_os::privacy_identity::trampoline_main`, which returns at once
        // for these arguments) ran anything else first; no
        // descriptor, thread or runtime has been created. Only resume validation
        // claims the named descriptors; no other code closes or replaces them.
        #[allow(unsafe_code)]
        let inherited = unsafe {
            subc_os::child_spawn::InheritedDescriptors::capture_daemon_resume(&path, key_fd)
        }
        .unwrap_or_else(|error| refuse_start(error));
        (path, key_fd, inherited)
    });
    if !resume_requested
        && args
            .iter()
            .any(|arg| arg == "--help" || arg == "-h" || arg == "help")
    {
        outln!(
            "ck-subc {} — CortexKit service\n\n\
             Started by the service manager; reads its configuration\n\
             from subc.jsonc under the XDG config directory.\n\n\
              flags:\n  \
                --version   print the version and exit\n  \
                --build-info print offline CortexKit version and build identity as JSON\n  \
                --causes     print the service's cause list as JSON, without starting it\n  \
                --config-store-root <absolute path> service-pinned configuration authority store\n  \
                --help      print this and exit\n\n\
             To inspect or control a running service use `ck` (`ck module list`,\n\
             `ck health`, `ck daemon`). Running this binary directly starts a service.",
            env!("CARGO_PKG_VERSION")
        );
        return;
    }

    // Refuse an invalid placement override before logging or bootstrap can write state.
    let placement = match cgroup_placement(std::env::var_os("SUBC_CGROUP_PLACEMENT").as_deref()) {
        Ok(placement) => placement,
        Err(error) => {
            eprintln!("ck-subc: refusing to start: {error}");
            process::exit(1);
        }
    };

    // Resolve the run directory before anything writes into it. A relative data
    // home would otherwise put the daemon's logs, journal and connection state
    // under whatever directory it was started from, so the daemon refuses to
    // start and names the variables to set. This goes to stderr because the
    // log sink lives inside the directory that could not be resolved.
    let run_dir = match subc_daemon::daemon_config::daemon_run_dir() {
        Ok(run_dir) => run_dir,
        Err(error) => {
            eprintln!("ck-subc: refusing to start: {error}");
            process::exit(1);
        }
    };
    let privacy_trampoline = match std::env::current_exe() {
        Ok(path) => path,
        Err(error) => {
            eprintln!("ck-subc: could not locate privacy trampoline: {error}");
            process::exit(1);
        }
    };
    #[cfg(target_os = "linux")]
    let upgrade_image = std::fs::File::open("/proc/self/exe");
    #[cfg(target_os = "macos")]
    let upgrade_image = rustix::fs::open(
        &privacy_trampoline,
        rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::NONBLOCK | rustix::fs::OFlags::CLOEXEC,
        rustix::fs::Mode::empty(),
    )
    .map(std::fs::File::from)
    .map_err(std::io::Error::from);
    if !resume_requested {
        start_logging(&run_dir);
        if config_store_root.as_ref().is_some_and(|root| {
            root.parent()
                .is_none_or(|parent| std::fs::read_dir(parent).is_err())
        }) {
            tracing::error!("--config-store-root requires a readable parent");
            eprintln!("ck-subc: --config-store-root requires a readable parent\nRun ck-subc --help for accepted arguments.");
            process::exit(2);
        }
    }
    let config = (|| {
        let config = subc_daemon::bootstrap::BootstrapConfig::from_env_for_daemon_binary()?
            .with_cgroup_placement(placement)
            .with_release(core_version())
            .with_prompt_words(std::sync::Arc::new(subc_core::prompt_words::Catalog));
        let config = match config_store_root {
            Some(root) => config.with_config_store_root(root)?,
            None => config,
        };
        let config = config.with_privacy_trampoline(privacy_trampoline);
        let config = match subc_core::setup::daemon_key_list_source() {
            Ok(Some(source)) => config.with_key_list_source(source),
            Ok(None) => config,
            Err(error) => {
                tracing::warn!(%error, "could not configure the CortexKit signing key list");
                config
            }
        };
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let config = config.with_upgrade_binary(
            upgrade_image,
            &core_version(),
            embedded_build_identity(option_env!("SUBC_BUILD_GIT_SHA"), 40),
        );
        #[cfg(all(
            feature = "test-support",
            any(target_os = "linux", target_os = "macos")
        ))]
        let config = if env!("CARGO_BIN_NAME") == "ck-subc-under-test" {
            config.with_upgrade_test_hooks()
        } else {
            config
        };
        #[cfg(feature = "test-support")]
        let config = match std::env::var("SUBC_TEST_SHUTDOWN_INTENT_WINDOW_MS") {
            Ok(ms) if env!("CARGO_BIN_NAME") == "ck-subc-under-test" => config
                .with_shutdown_intent_window(std::time::Duration::from_millis(
                    ms.parse()
                        .expect("test shutdown intent window must be milliseconds"),
                )),
            _ => config,
        };
        #[cfg(feature = "test-support")]
        let config = if env!("CARGO_BIN_NAME") == "ck-subc-under-test" {
            config.with_test_operator_app_harness_from_env()
        } else {
            config
        };
        Ok::<_, subc_daemon::bootstrap::BootstrapError>(config)
    })()
    .unwrap_or_else(|error| refuse_start(error));
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if let Some((path, key_fd, inherited)) = resume {
        let resume =
            subc_daemon::bootstrap::ResumeBootstrap::validate(config, &path, key_fd, inherited)
                .unwrap_or_else(|error| refuse_start(error));
        start_logging(&run_dir);
        daemon_main(resume.run());
    }
    daemon_main(subc_daemon::bootstrap::run_with_config(config));
}

fn start_logging(run_dir: &std::path::Path) {
    if let Err(err) = init_tracing(run_dir) {
        eprintln!("ck-subc: failed to initialize logging: {err}");
        process::exit(1);
    }
    install_panic_hook();
}

fn refuse_start(error: impl std::fmt::Display) -> ! {
    tracing::error!(%error, "ck-subc: refusing to start");
    eprintln!("ck-subc: refusing to start: {error}");
    process::exit(1);
}

fn daemon_main(
    start: impl std::future::Future<Output = Result<(), subc_daemon::bootstrap::BootstrapError>>,
) -> ! {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    match subc_os::open_files::raise_soft_limit() {
        Ok((previous_soft, new_soft)) => tracing::info!(
            previous_soft,
            new_soft,
            "open-file soft limit for daemon and child processes"
        ),
        Err(error) => tracing::warn!(%error, "could not raise the open-file soft limit"),
    }
    #[cfg(windows)]
    match subc_os::process_priority::leave_background_priority() {
        Ok((before, now)) if before == now => {}
        Ok((before, now)) => tracing::info!(
            ?before,
            ?now,
            "raised the priority that Task Scheduler gave the daemon; modules inherit it"
        ),
        Err(error) => tracing::warn!(%error, "could not raise the daemon's priority to normal"),
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .on_thread_start(|| {
            subc_os::protect_current_thread().expect("protect daemon runtime thread")
        })
        .enable_all()
        .build()
        .expect("build daemon runtime");
    if let Err(err) = runtime.block_on(start) {
        tracing::error!(error = %err, "subc-core failed");
        eprintln!("subc-core: {err}");
        process::exit(1);
    }
    tracing::info!("daemon exiting: bootstrap completed normally");
    // The bounded SIGTERM path has already announced the shutdown, closed every
    // connection so modules saw EOF, and ended any child still running at its
    // own bounded deadline. Exit without dropping the Tokio runtime: tearing down every
    // task adds nothing at this point, and supervised Child handles use
    // kill_on_drop, so a destructor would be a second, unbounded-order kill
    // path next to the deliberate one. Process exit closes the descriptors.
    process::exit(0);
}

#[derive(Debug)]
struct DaemonArgs {
    config_store_root: Option<PathBuf>,
    resume: Option<(PathBuf, i32)>,
}

fn parse_daemon_args(args: &[OsString]) -> Result<DaemonArgs, String> {
    let mut root = None;
    let mut handover = None;
    let mut key_fd = None;
    let mut probe = false;
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        if arg == "--config-store-root" {
            if root.is_some() {
                return Err("--config-store-root may be given only once".into());
            }
            let path = args
                .next()
                .ok_or("--config-store-root requires an absolute path")?;
            let path = std::path::PathBuf::from(path);
            if !path.is_absolute() {
                return Err("--config-store-root requires an absolute path".into());
            }
            root = Some(path);
        } else if arg == "--resume-handover" {
            if handover.is_some() {
                return Err("--resume-handover may be given only once".into());
            }
            handover = Some(PathBuf::from(
                args.next().ok_or("--resume-handover requires a path")?,
            ));
        } else if arg == "--handover-key-fd" {
            if key_fd.is_some() {
                return Err("--handover-key-fd may be given only once".into());
            }
            key_fd = Some(
                args.next()
                    .and_then(|fd| fd.to_str()?.parse::<i32>().ok())
                    .filter(|fd| *fd > 2)
                    .ok_or("--handover-key-fd requires a descriptor above 2")?,
            );
        } else if matches!(
            arg.to_str(),
            Some("--help" | "-h" | "help" | "--version" | "--build-info")
        ) {
            probe = true;
        } else {
            return Err(format!("unexpected argument '{}'", arg.to_string_lossy()));
        }
    }
    let resume = match (handover, key_fd) {
        (Some(path), Some(fd)) if !probe => Some((path, fd)),
        (None, None) => None,
        (Some(_), Some(_)) => {
            return Err("resume arguments cannot be combined with a startup probe".into())
        }
        _ => return Err("--resume-handover and --handover-key-fd must be given together".into()),
    };
    Ok(DaemonArgs {
        config_store_root: root,
        resume,
    })
}

/// The binary uses the caller's cgroup in production; test harnesses can opt out
/// without changing the default for installed daemons.
fn cgroup_placement(
    value: Option<&std::ffi::OsStr>,
) -> Result<subc_daemon::bootstrap::CgroupPlacementConfig, String> {
    use subc_daemon::bootstrap::CgroupPlacementConfig;
    match value {
        None => Ok(CgroupPlacementConfig::Current),
        Some(value) if value == "disabled" => Ok(CgroupPlacementConfig::Disabled),
        Some(value) => Err(format!(
            "SUBC_CGROUP_PLACEMENT must be 'disabled' when set (got {:?})",
            value
        )),
    }
}

fn init_tracing(run_dir: &std::path::Path) -> Result<(), cortexkit_log::InitError> {
    let config_path = subc_daemon::daemon_config::default_config_path();
    // THIS eprintln! MUST STAY ON STDERR. It is the daemon's only pre-subscriber
    // channel: a failure to read logging config happens BEFORE the file sink exists,
    // so a message about it cannot go to the file sink. Everything else the daemon
    // says goes to subc.log (see install_tracing below), which makes this arm look
    // like dead code precisely when the daemon is working -- it only ever fires when
    // logging itself is broken. A consumer's hermetic test lane keeps the daemon's
    // piped stderr as post-mortem text in failure messages for exactly this line;
    // folding it into the file sink would silence the one report that cannot use it.
    let logging = subc_daemon::daemon_config::load_logging(&config_path)
        .map_err(|error| {
            eprintln!(
                "ck-subc: could not read daemon logging config from {}: {error}; using defaults",
                config_path.display()
            );
        })
        .ok()
        .flatten();
    // Secure the run directory BEFORE anything opens a sink inside it. The log
    // sink creates its parents with create_dir_all, which lands 0755 on a default
    // desk, and whichever creator runs first fixes the mode for every later one --
    // the connection-file writer builds parents at 0700 but returns early when the
    // directory exists. Doing it here makes the daemon the first creator on a
    // clean box and the tightener on an existing one.
    match subc_daemon::daemon_config::ensure_daemon_run_dir_private() {
        Ok(_) => {}
        Err(error) => eprintln!(
            "ck-subc: could not secure the run directory at {}: {error}; continuing, \
             but another account on this host may be able to list it",
            run_dir.display()
        ),
    }
    let logs_dir = run_dir.join("logs");
    install_tracing(daemon_logger_config(logs_dir, logging.as_ref()))
}

// The daemon logs as module `subc` into `run/logs/subc.<YYYY-MM-DD>.log`, the
// same r2 segment shape every module writes, so `ck module logs` and any
// tail-by-date reader treat it like the rest of the fleet. `run/logs/` is not
// a module data directory, which is why the path is assembled here rather than
// through `Config::for_module`.
fn daemon_logger_config(
    logs_dir: PathBuf,
    logging: Option<&subc_daemon::daemon_config::LoggingConfig>,
) -> Config {
    Config {
        module_id: "subc".to_string(),
        logs_dir,
        bound: Vec::new(),
        spec: logging.map(|config| config.filter_spec("subc")),
        retention: logging.map_or_else(
            SegmentRetention::default,
            subc_daemon::daemon_config::LoggingConfig::segment_retention,
        ),
        redactor: None,
        clock: None,
    }
}

fn install_tracing(config: Config) -> Result<(), cortexkit_log::InitError> {
    // cortexkit-log owns one process-global file sink and does not expose a
    // cheap tee layer. The daemon therefore writes directly to its dated
    // segment only; stdout is intentionally not a second logging destination.
    cortexkit_log::init(config).map(|_| ())
}

fn install_panic_hook() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let payload = info
            .payload()
            .downcast_ref::<&str>()
            .copied()
            .or_else(|| info.payload().downcast_ref::<String>().map(String::as_str))
            .unwrap_or("<non-string panic payload>");
        let location = info
            .location()
            .map(|location| location.to_string())
            .unwrap_or_else(|| "<unknown>".to_string());
        let thread = std::thread::current();
        tracing::error!(
            payload,
            location,
            thread = thread.name().unwrap_or("<unnamed>"),
            "daemon panicked"
        );
        // Keep Rust's stderr diagnostic (and any earlier hook) as well as the log.
        previous(info);
    }));
}

#[cfg(test)]
mod tests {
    #[test]
    fn config_store_root_parser_accepts_absolute_service_argument() {
        let path = std::env::current_dir()
            .unwrap()
            .join("isolated-config-store");
        assert_eq!(
            super::parse_daemon_args(&[
                "--config-store-root".into(),
                path.clone().into_os_string()
            ])
            .unwrap()
            .config_store_root,
            Some(path)
        );
        assert_eq!(
            super::parse_daemon_args(&[]).unwrap().config_store_root,
            None
        );
        assert!(super::parse_daemon_args(&["status".into()]).is_err());
    }

    #[test]
    fn config_store_root_parser_refuses_relative_path() {
        assert!(super::parse_daemon_args(&[
            "--config-store-root".into(),
            "relative/config".into()
        ])
        .unwrap_err()
        .contains("absolute"));
    }

    #[test]
    fn config_store_root_parser_refuses_duplicate_argument() {
        let path = std::env::current_dir()
            .unwrap()
            .join("isolated-config-store")
            .into_os_string();
        assert!(super::parse_daemon_args(&[
            "--config-store-root".into(),
            path.clone(),
            "--config-store-root".into(),
            path
        ])
        .unwrap_err()
        .contains("only once"));
    }

    #[test]
    fn resume_flags_require_one_path_and_one_non_stdio_fd() {
        let parse = |args: &[&str]| {
            super::parse_daemon_args(&args.iter().map(OsString::from).collect::<Vec<_>>())
        };
        assert_eq!(
            parse(&["--handover-key-fd", "3", "--resume-handover", "/x/handover"])
                .unwrap()
                .resume,
            Some((PathBuf::from("/x/handover"), 3))
        );
        for invalid in [
            &["--resume-handover", "/x/handover"][..],
            &["--handover-key-fd", "3"],
            &["--resume-handover", "/x/handover", "--handover-key-fd", "2"],
            &[
                "--resume-handover",
                "/x/handover",
                "--handover-key-fd",
                "3",
                "--handover-key-fd",
                "4",
            ],
            &[
                "--resume-handover",
                "/x/handover",
                "--handover-key-fd",
                "3",
                "--build-info",
            ],
        ] {
            assert!(parse(invalid).is_err(), "accepted {invalid:?}");
        }
    }
    use std::{
        fs,
        sync::Arc,
        time::{Duration, UNIX_EPOCH},
    };

    use super::*;

    #[derive(Clone, Default)]
    struct PanicLog(Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for PanicLog {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn panic_hook_probe(
        test_name: &str,
        check: impl FnOnce(&str, usize),
    ) -> Option<std::process::Output> {
        // Hooks are process-global. A separate test process keeps other tests'
        // panics and subscribers out of this probe, even in a parallel test run.
        const CHILD: &str = "SUBC_PANIC_HOOK_TEST_CHILD";
        if std::env::var(CHILD).as_deref() != Ok(test_name) {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", test_name, "--nocapture"])
                .env(CHILD, test_name)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "panic hook probe failed:\n{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return Some(output);
        }

        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hook_calls = Arc::clone(&calls);
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            hook_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            previous(info);
        }));
        install_panic_hook();
        let log = PanicLog::default();
        let writer = log.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .without_time()
            .with_writer(move || writer.clone())
            .finish();
        let join = std::thread::Builder::new()
            .name("panic-hook-probe".to_string())
            .spawn(move || {
                tracing::subscriber::with_default(subscriber, || {
                    panic!("panic hook probe payload");
                });
            })
            .unwrap();
        assert!(join.join().is_err());
        // Restore the default before assertions, so a failed assertion cannot
        // masquerade as a panic observed by the hook under test.
        drop(std::panic::take_hook());
        let output = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
        check(&output, calls.load(std::sync::atomic::Ordering::SeqCst));
        None
    }

    #[test]
    fn panic_hook_logs_payload_location_and_thread_at_error() {
        panic_hook_probe(
            "tests::panic_hook_logs_payload_location_and_thread_at_error",
            |output, _| {
                assert_eq!(output.lines().count(), 1, "{output}");
                for expected in [
                    "ERROR",
                    "daemon panicked",
                    "payload=\"panic hook probe payload\"",
                    "location=",
                    "main.rs:",
                    "thread=\"panic-hook-probe\"",
                ] {
                    assert!(output.contains(expected), "missing {expected:?}: {output}");
                }
            },
        );
    }

    #[test]
    fn panic_hook_chains_to_previous_hook() {
        let output = panic_hook_probe("tests::panic_hook_chains_to_previous_hook", |_, calls| {
            assert_eq!(calls, 1, "the previous hook must run exactly once");
        });
        if let Some(output) = output {
            assert!(
                String::from_utf8_lossy(&output.stderr).contains("panic hook probe payload"),
                "Rust's default hook must still write to stderr"
            );
        }
    }

    #[test]
    fn offline_build_identity_never_reports_missing_or_dirty_sha_as_verified() {
        assert_eq!(embedded_build_identity(None, 40), None);
        assert_eq!(embedded_build_identity(Some("unavailable"), 40), None);
        let sha = "a".repeat(40);
        assert_eq!(embedded_build_identity(Some(&sha), 40), Some(sha.as_str()));
        assert_eq!(
            embedded_build_identity(Some(&format!("{sha}-dirty")), 40),
            None
        );
    }

    #[test]
    fn cgroup_placement_override_requires_exact_disabled_value() {
        use subc_daemon::bootstrap::CgroupPlacementConfig;
        assert_eq!(cgroup_placement(None), Ok(CgroupPlacementConfig::Current));
        assert_eq!(
            cgroup_placement(Some(std::ffi::OsStr::new("disabled"))),
            Ok(CgroupPlacementConfig::Disabled)
        );
        let error = cgroup_placement(Some(std::ffi::OsStr::new("current"))).unwrap_err();
        assert!(error.contains("SUBC_CGROUP_PLACEMENT"), "{error}");
        assert!(cgroup_placement(Some(std::ffi::OsStr::new(""))).is_err());
    }

    #[test]
    fn daemon_log_line_matches_the_authority_fixture_byte_for_byte_without_ansi() {
        let temp = cortexkit_test_support::ScratchDir::new("subc-daemon-log-format");
        let logs_dir = temp.path().to_path_buf();
        let mut config = daemon_logger_config(logs_dir.clone(), None);
        config.module_id = "fusiform".to_string();
        config.clock = Some(Arc::new(|| {
            UNIX_EPOCH + Duration::from_millis(1_788_604_863_123)
        }));
        install_tracing(config).unwrap();

        tracing::info!(
            version = 1_788_526_509_641_u64,
            eras = 22_u64,
            facts_changed = 0_u64,
            arrived = 2_u64,
            "poll changed"
        );
        // The clock is pinned to 2026-09-05, so the segment is that day's.
        let line = fs::read_to_string(logs_dir.join("fusiform.2026-09-05.log")).unwrap();
        let fixture: serde_json::Value =
            serde_json::from_str(include_str!("../tests/fixtures/log_format_golden.json")).unwrap();
        let expected = fixture["cases"]
            .as_array()
            .unwrap()
            .iter()
            .find(|case| case["name"] == "plain-info-no-bound")
            .unwrap()["line"]
            .as_str()
            .unwrap();
        assert_eq!(line, format!("{expected}\n"));
        assert!(!line.contains('\u{1b}'));

        // THE DAEMON'S OWN LOGGER NAMES, READ BACK FROM THE FILE. A `target:`
        // string is opaque to the compiler and checked by nothing until an
        // operator filters on it, and by then the symptom is silence: under
        // r2 a `::` path target maps to the BARE module id, so the four
        // `target: "subc_daemon::control"` sites in control.rs rendered as
        // root `subc:` for a week while looking like they named a component.
        // The subscriber is process-global, which is why this lives in the
        // same test as the install above rather than beside it.
        tracing::info!(target: "control", "component line");
        tracing::info!(target: "subc_daemon::control", "path-shaped target");
        let lines = fs::read_to_string(logs_dir.join("fusiform.2026-09-05.log")).unwrap();
        let rendered: Vec<&str> = lines.lines().collect();
        assert_eq!(rendered.len(), 3, "{lines}");
        assert!(
            rendered[1].contains(" fusiform.control: component line"),
            "a segment-grammar target must render as <module>.<component>: {}",
            rendered[1]
        );
        assert!(
            rendered[2].contains(" fusiform: path-shaped target"),
            "a `::` target must map to the bare module id, never a component: {}",
            rendered[2]
        );
    }
}
