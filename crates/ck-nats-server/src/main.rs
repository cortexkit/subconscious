mod doctor;

use std::{ffi::OsStr, path::PathBuf, process::ExitCode};

const USAGE: &str =
    "usage: ck-nats-server --version | -c <server.conf> --subc <connection file> [--engine <path>]";

fn arguments() -> Result<(PathBuf, PathBuf, PathBuf), String> {
    let mut config = None;
    let mut engine = None;
    let mut connection = None;
    let mut args = std::env::args_os().skip(1);
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("-c" | "--config") => {
                config = Some(PathBuf::from(args.next().ok_or("missing config path")?))
            }
            Some("--engine") => {
                engine = Some(PathBuf::from(args.next().ok_or("missing engine path")?))
            }
            Some("--subc") => {
                connection = Some(PathBuf::from(
                    args.next().ok_or("missing subc connection path")?,
                ));
            }
            _ => return Err(format!("unknown argument: {}", arg.to_string_lossy())),
        }
    }
    let config = config.ok_or(USAGE)?;
    let engine = match engine {
        Some(path) => path,
        None => default_engine().map_err(|e| e.to_string())?,
    };
    Ok((
        config,
        engine,
        connection.ok_or("--subc <connection file> is required")?,
    ))
}

fn default_engine() -> std::io::Result<PathBuf> {
    Ok(std::env::current_exe()?.with_file_name(if cfg!(windows) {
        "ck-nats-engine.exe"
    } else {
        "ck-nats-engine"
    }))
}

fn main() -> ExitCode {
    subc_os::protect_current_thread().expect("protect main thread");
    if std::env::args_os().nth(1).as_deref() == Some(OsStr::new("doctor")) {
        return doctor::run();
    }
    // The engine inherits this, so its message store is private, too.
    subc_os::keep_new_files_private();
    runtime(subc_os::protect_current_thread)
        .expect("build the runtime")
        .block_on(serve());
    ExitCode::SUCCESS
}

/// The async runtime, in which every thread runs `protect` before anything
/// else. On Windows, another program of the same account could otherwise take
/// over one of them.
fn runtime(protect: fn() -> std::io::Result<()>) -> std::io::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .on_thread_start(move || protect().expect("protect runtime thread"))
        .enable_all()
        .build()
}

async fn serve() {
    if std::env::args_os().any(|arg| arg == "--version") {
        cortexkit_cli_output::outln!("ck-nats-server {}", env!("CARGO_PKG_VERSION"));
        return;
    }
    if std::env::args_os().any(|arg| arg == "--help" || arg == "-h") {
        cortexkit_cli_output::outln!("{USAGE}");
        return;
    }
    let result = async {
        let (config, engine, connection) = arguments()?;
        // Consume the launch-secret pipe before the engine can inherit it.
        subc_client_rs::launch_nonce().map_err(|e| e.to_string())?;
        ck_nats_server::run(config, engine, connection).await
    }
    .await;
    if let Err(error) = result {
        eprintln!("ck-nats-server: {error}\n{USAGE}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod runtime_tests {
    use std::cell::Cell;

    thread_local!(static PROTECTED: Cell<bool> = const { Cell::new(false) });

    #[test]
    fn every_thread_of_the_runtime_is_protected_before_it_works() {
        let runtime = super::runtime(|| {
            PROTECTED.set(true);
            Ok(())
        })
        .unwrap();
        let (task, blocking) = runtime.block_on(async {
            (
                tokio::spawn(async { PROTECTED.get() }).await.unwrap(),
                tokio::task::spawn_blocking(|| PROTECTED.get())
                    .await
                    .unwrap(),
            )
        });
        assert!(task && blocking);
    }
}
