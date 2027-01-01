use std::{env, io::IsTerminal, path::Path, sync::Arc, time::Duration};

use ck_ui::{model::ServiceStatus, RunExit};

use super::{
    ck_setup_cli, ck_upgrade_cli, next_step, running_executable, setup, CkDaemonService, CkError,
};

pub(super) const NOT_SET_UP_MESSAGE: &str =
    "CortexKit isn't set up on this computer yet. Run `ck setup` to install it.";
pub(super) const NOT_SET_UP_CODE: &str = "not_set_up";

pub(super) fn before_runtime() {
    let mut args = env::args_os();
    let ckni = args
        .next()
        .as_deref()
        .map(Path::new)
        .is_some_and(super::invoked_as_ckni);
    if !ckni && args.next().is_some_and(|arg| arg == "--causes") && args.next().is_none() {
        print!("{}", subc_core::causes::CAUSES_JSON);
        std::process::exit(0);
    }
    setup::proxy::answer_if_asked();
    // Before the runtime: only a single thread may change environment variables.
    subc_transport::ServiceHomes::take_over();
    setup::find_runtime_folder();
    setup::leave_session_temp();
    setup::proxy::take_over_setting();
}

/// Test-support builds may give local-index integration tests more time than
/// the dashboard's production refresh budget. Shipped `ck` always uses the
/// production constant.
pub(super) fn bare_refresh_budget() -> Duration {
    #[cfg(feature = "test-support")]
    if let Some(milliseconds) = env::var("CK_TEST_BARE_REFRESH_BUDGET_MS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
    {
        return Duration::from_millis(milliseconds);
    }

    setup::BARE_REFRESH_BUDGET
}

pub(super) fn print_not_set_up_json() {
    println!(
        "{}",
        serde_json::json!({"code": NOT_SET_UP_CODE, "message": NOT_SET_UP_MESSAGE})
    );
}

/// What `ck` settles before its first output, and what the system needs before
/// `ck` reads a key or changes an app; only macOS needs something. No step may
/// stop `ck`: most commands work without them.
pub(super) fn prepare(argv: &[std::ffi::OsString]) {
    // Output to a file or another program keeps its usual characters.
    if std::io::stdout().is_terminal() {
        ck_ui::glyphs::choose_for_terminal();
    }
    #[cfg(target_os = "macos")]
    {
        subc_os::settle_before_forks();
        // The install script hands setup /dev/tty.
        let _ = subc_os::name_the_input_terminal();
        if may_change_apps(argv) {
            // Without it, ck still works where the terminal may manage apps.
            let _ = subc_os::answer_for_itself();
        }
    }
    #[cfg(not(target_os = "macos"))]
    let _ = argv;
}

/// Whether this command can place or repair an app, the service's own included,
/// and an app is there already. See `subc_os::answer_for_itself`.
#[cfg(target_os = "macos")]
fn may_change_apps(argv: &[std::ffi::OsString]) -> bool {
    changes_apps(argv)
        && setup::data_directory().is_ok_and(|data| data.join("apps").is_dir())
        // Under its own identity, a `ck` on another disk would lose the
        // terminal's permission to read that disk.
        && env::current_exe().is_ok_and(|program| !program.starts_with("/Volumes"))
}

#[cfg(any(target_os = "macos", test))]
fn changes_apps(argv: &[std::ffi::OsString]) -> bool {
    let command = argv
        .iter()
        .skip(1)
        .find(|argument| !argument.to_string_lossy().starts_with('-'));
    // `ck` alone can go on with setup or an update.
    command.is_none_or(|command| {
        ["setup", "upgrade", "app", "daemon", "doctor"]
            .iter()
            .any(|name| command == name)
    })
}

#[test]
fn setup_answers_for_itself_like_the_update_that_it_can_run() {
    let changes = |line: &str| {
        let argv: Vec<_> = line.split(' ').map(std::ffi::OsString::from).collect();
        changes_apps(&argv)
    };
    // Setup runs an update in its own process, and for the desktop app in the
    // process that the third command stands for.
    for line in [
        "ck",
        "ck setup",
        "ck upgrade --plan 00 --backup --stream-worker 1-2",
    ] {
        assert!(changes(line), "{line}");
    }
    assert!(!changes("ck module list"));
}

fn uses_default_connection(connection: Option<&Path>) -> bool {
    connection.is_none()
        && !env::var_os("SUBC_CONNECTION_FILE").is_some_and(|value| !value.is_empty())
}

pub(super) fn service_status(connection: Option<&Path>) -> ServiceStatus {
    match setup::installed_service_facts() {
        Ok(facts) if uses_default_connection(connection) && !facts.installed => {
            ServiceStatus::NotInstalled
        }
        Ok(facts) if uses_default_connection(connection) && !facts.loaded => {
            ServiceStatus::NotLoaded
        }
        Ok(facts) => ServiceStatus::Other(facts.summary()),
        Err(_) => ServiceStatus::Other("unknown".into()),
    }
}

/// What a missing connection file means on a computer without CortexKit. Every
/// other error stays as it is.
pub(super) fn or_not_set_up(error: CkError, json: bool, subc: Option<&Path>) -> CkError {
    // An explicitly selected daemon needn't be installed as a local service.
    if matches!(error, CkError::Discovery { .. })
        && uses_default_connection(subc)
        && setup::installed_service_facts().is_ok_and(|facts| !facts.installed)
    {
        CkError::NotSetUp { json }
    } else {
        error
    }
}

/// The same for a command that answers something without a connection, too: only the
/// missing installation ends it.
pub(super) fn unless_not_set_up<T>(
    connected: Result<T, CkError>,
    json: bool,
    subc: Option<&Path>,
) -> Result<Result<T, CkError>, CkError> {
    match connected.map_err(|error| or_not_set_up(error, json, subc)) {
        Err(missing @ CkError::NotSetUp { .. }) => Err(missing),
        connected => Ok(connected),
    }
}

/// Refuse a command that works without the service, but not without an installation.
pub(super) fn require_installation(json: bool, subc: Option<&Path>) -> Result<(), CkError> {
    let nothing_here = service_status(subc) == ServiceStatus::NotInstalled
        && setup::data_directory().is_ok_and(|root| !root.join("bin").exists());
    if nothing_here {
        Err(CkError::NotSetUp { json })
    } else {
        Ok(())
    }
}

/// What helps when the service didn't answer.
pub(super) fn no_answer_step(subc: Option<&Path>) -> String {
    if !uses_default_connection(subc) {
        return "Check the path of the connection file that you gave.".into();
    }
    match service_status(subc) {
        ServiceStatus::NotLoaded => next_step("ck stack start", "to start CortexKit", None),
        _ => STARTING.into(),
    }
}

/// Also right after the computer started: the service manager has the service,
/// but the service doesn't answer yet.
const STARTING: &str =
    "CortexKit may still be starting. Try again in a moment. If it still doesn't answer, run `ck doctor`.";

pub(super) fn decorate_error(error: CkError, json: bool, subc: Option<&Path>) -> CkError {
    let error = or_not_set_up(error, json, subc);
    if json || matches!(error, CkError::NotSetUp { .. }) {
        return error;
    }
    let footer = match &error {
        CkError::Discovery { .. } | CkError::Connection { .. } => Some(no_answer_step(subc)),
        CkError::Rejected { message, .. }
            if message.contains("module_id '") && message.contains("not supervised") =>
        {
            Some(next_step("ck module list", "to see valid module ids", subc))
        }
        CkError::Rejected { message, .. } if message.contains("unknown provider '") => {
            Some(next_step("ck quota", "to list connected providers", subc))
        }
        _ => None,
    };
    match footer {
        Some(footer) => CkError::WithFooter {
            error: Box::new(error),
            footer,
        },
        None => error,
    }
}

/// Runs the app and hands the restored terminal to the normal setup flow if
/// requested. The live layer keeps watching for the daemon while setup runs.
pub(super) async fn run_app(subc: Option<&Path>) -> Result<(), CkError> {
    let service = Arc::new(CkDaemonService {
        subc: subc.map(Path::to_path_buf),
    });
    let mut options = ck_ui::live::LiveOptions::new(subc.map(Path::to_path_buf), service);
    // Settings → Updates runs the same engine as `ck upgrade`, for this ck.
    // Without its own path, ck can't tell which installed ck it is, and the
    // section says it can't check.
    if let Ok(executable) = running_executable() {
        options.upgrade = Some(Arc::new(setup::wizard::SetupUpgradeService::new(
            executable,
            Box::new(ck_upgrade_cli::CkUpgradeDaemon {
                subc: subc.map(Path::to_path_buf),
            }),
            tokio::runtime::Handle::current(),
        )));
    }
    let live = ck_ui::live::start(options);
    loop {
        let exit = ck_ui::run_with(
            live.snapshots.clone(),
            ck_ui::RunOptions {
                requests: Some(live.requests.clone()),
                ask_in_terminal: Some(Arc::new(super::ck_terminal_confirm::for_app)),
                ..ck_ui::RunOptions::default()
            },
        )
        .await
        .map_err(|error| CkError::Message(format!("the ck app stopped: {error}")))?;
        match exit {
            RunExit::Quit => return Ok(()),
            RunExit::Setup => {
                let setup = ck_setup_cli::setup_command(
                    &running_executable()?,
                    &setup::SetupRequest::install(Vec::new()),
                    false,
                    false,
                )
                .await?;
                if setup == ck_setup_cli::SetupCompletion::Skipped {
                    return Ok(());
                }
            }
            RunExit::SetupJoin => {
                if let Err(error) =
                    ck_setup_cli::join_command(&running_executable()?, subc, false, false, false)
                        .await
                {
                    eprintln!("{error}");
                }
            }
        }
    }
}

/// Runs the whole program. The first thread of a program has 1 MB of stack on
/// Windows and 8 MB on the other systems, and a setup needs more than one.
pub(crate) fn run_to_its_end<F: std::future::Future<Output = ()>>(program: fn() -> F) {
    let run = move || {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("start the runtime")
            .block_on(program());
    };
    if cfg!(not(windows)) {
        return run();
    }
    let thread = std::thread::Builder::new().stack_size(8 << 20);
    std::thread::scope(|scope| {
        let ended = thread
            .spawn_scoped(scope, run)
            .expect("start a thread")
            .join();
        if let Err(panic) = ended {
            std::panic::resume_unwind(panic);
        }
    });
}
